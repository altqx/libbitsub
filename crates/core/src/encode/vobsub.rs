//! VobSub (`.idx` + `.sub`) and raw `S_VOBSUB` track encoder.
//!
//! Produces DVD-Video compliant 2-bit interlaced RLE SubPicture Units (SPUs),
//! optional `CHG_COLCON` (`0x07`) multi-band color/contrast overrides for >4-color
//! cues, 2048-byte MPEG-2 Program Stream (PS) `.sub` sectors, v7 `.idx` index files,
//! and stripped Matroska `S_VOBSUB` `CodecPrivate` + raw SPU tracks.

use std::borrow::Cow;
use std::fmt::Write;

use super::{
    ColconBand, DitherMode, EncodeCue, EncodeError, EncodeRegion, PixelBuffer, TimelineMode,
    build_global_vobsub_palette_iter, composite_regions_to_rgba, flatten_timeline_cow,
    flatten_timeline_owned, quantize_vobsub_cue,
};

/// Default maximum SPU payload size (`u16::MAX - 9 = 65,526` bytes) for safe
/// `.mks` / `libbitsub` single-PES round-trip.
pub const DEFAULT_MAX_SPU_BYTES: usize = 65_526;

/// Strict DVD-Video hardware maximum SPU payload size (`53,220` bytes).
pub const STRICT_DVD_MAX_SPU_BYTES: usize = 53_220;

/// MPEG-2 Program Stream sector size used by DVD-Video / VobSub `.sub` files.
const SUB_SECTOR_SIZE: usize = 2048;

/// 14-byte DVD MPEG-2 Pack Header (`00 00 01 BA`, SCR=0, 10.08 Mbps mux rate, 0 stuffing).
const MPEG2_PACK_HEADER: [u8; 14] = [
    0x00, 0x00, 0x01, 0xBA, // Pack start code
    0x44, 0x00, 0x04, 0x00, 0x04, 0x01, // SCR = 0 (MPEG-2 marker 01)
    0x01, 0x89, 0xC3, // Program mux rate (10.08 Mbps, marker bits 11)
    0xF8, // Reserved 5 bits (11111) | pack_stuffing_length = 0
];

/// Configuration options for VobSub (`.idx` + `.sub`) and raw `S_VOBSUB` encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VobSubEncodeOptions {
    /// Video canvas width in pixels (default `720`, max `4095`).
    pub screen_width: u16,
    /// Video canvas height in pixels (default `480`, max `4095`).
    pub screen_height: u16,
    /// Two-letter ISO 639-1 language code for `.idx` `id:` line (default `"en"`).
    pub language: String,
    /// Subpicture stream index `0..=31` (substream ID `0x20 + track_index`, default `0`).
    pub track_index: u8,
    /// Optional explicit 16-entry RGB `.idx` palette; derived automatically when `None`.
    pub palette: Option<[[u8; 3]; 16]>,
    /// Dithering mode applied during per-cue quantization (default `DitherMode::None`).
    pub dither: DitherMode,
    /// Overlap handling strategy (default `TimelineMode::FlattenOverlaps`).
    pub timeline_mode: TimelineMode,
    /// Emit DVD `CHG_COLCON` (`0x07`) overrides when a cue genuinely benefits from >4 colors
    /// (default `true`). Cues with `<= 4` colors never emit `CHG_COLCON`.
    pub allow_chg_colcon: bool,
    /// Pad odd cue heights (including `height == 1`) to even `>= 2` with a transparent row for
    /// FFmpeg and DVD player compatibility (default `true`).
    pub even_height: bool,
    /// Maximum allowed SPU byte size (default `65_526`; use `53_220` for strict DVD-Video).
    pub max_spu_bytes: usize,
}

impl Default for VobSubEncodeOptions {
    fn default() -> Self {
        Self {
            screen_width: 720,
            screen_height: 480,
            language: "en".to_string(),
            track_index: 0,
            palette: None,
            dither: DitherMode::None,
            timeline_mode: TimelineMode::FlattenOverlaps,
            allow_chg_colcon: true,
            even_height: true,
            max_spu_bytes: DEFAULT_MAX_SPU_BYTES,
        }
    }
}

/// Complete encoded VobSub pair (`.idx` text + MPEG-2 PS `.sub` bytes + 16-color RGB palette).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVobSub {
    pub idx: String,
    pub sub: Vec<u8>,
    pub palette: [[u8; 3]; 16],
}

/// A single raw DVD SubPicture Unit (SPU) packet without MPEG-2 PS/PES framing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVobSubPacket {
    pub start_ms: u32,
    pub duration_ms: u32,
    pub spu: Vec<u8>,
    pub forced: bool,
}

/// Container-ready raw `S_VOBSUB` track suitable for Matroska `.mks` muxing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVobSubTrack {
    pub codec_private: String,
    pub palette: [[u8; 3]; 16],
    pub language: String,
    pub packets: Vec<RawVobSubPacket>,
}

/// Stateful VobSub / raw `S_VOBSUB` encoder.
#[derive(Debug, Clone)]
pub struct VobSubEncoder {
    options: VobSubEncodeOptions,
    cues: Vec<EncodeCue>,
}

impl VobSubEncoder {
    /// Create a new VobSub encoder with the given options.
    pub fn new(options: VobSubEncodeOptions) -> Self {
        Self {
            options,
            cues: Vec::new(),
        }
    }

    /// Queue a timed subtitle cue for encoding.
    pub fn add_cue(&mut self, cue: EncodeCue) {
        self.cues.push(cue);
    }

    /// Encode all queued cues into a VobSub `.idx` + `.sub` pair.
    pub fn finish(self) -> Result<EncodedVobSub, EncodeError> {
        let track_index = self.options.track_index;
        let raw = self.finish_raw_track()?;
        Ok(mux_raw_track_to_vobsub(&raw, track_index))
    }

    /// Encode all queued cues into a container-ready `RawVobSubTrack` (`S_VOBSUB`).
    pub fn finish_raw_track(self) -> Result<RawVobSubTrack, EncodeError> {
        encode_vobsub_raw_track_owned(self.cues, self.options)
    }
}

/// Encode cues directly into a VobSub `.idx` + `.sub` pair.
pub fn encode_vobsub(
    cues: &[EncodeCue],
    options: VobSubEncodeOptions,
) -> Result<EncodedVobSub, EncodeError> {
    let track_index = options.track_index;
    let raw = encode_vobsub_raw_track(cues, options)?;
    Ok(mux_raw_track_to_vobsub(&raw, track_index))
}

/// Encode cues into a raw `S_VOBSUB` track (stripped `.idx` `CodecPrivate` + raw SPU packets).
pub fn encode_vobsub_raw_track(
    cues: &[EncodeCue],
    options: VobSubEncodeOptions,
) -> Result<RawVobSubTrack, EncodeError> {
    validate_options(&options)?;

    let normalized = flatten_timeline_cow(
        cues,
        options.screen_width,
        options.screen_height,
        options.timeline_mode,
    )?;

    let palette = options
        .palette
        .unwrap_or_else(|| build_global_vobsub_palette_iter(normalized.iter().map(|c| c.as_ref())));

    encode_normalized_vobsub_cues(normalized.iter().map(|c| c.as_ref()), palette, &options)
}

fn encode_vobsub_raw_track_owned(
    cues: Vec<EncodeCue>,
    options: VobSubEncodeOptions,
) -> Result<RawVobSubTrack, EncodeError> {
    validate_options(&options)?;

    let normalized = flatten_timeline_owned(
        cues,
        options.screen_width,
        options.screen_height,
        options.timeline_mode,
    )?;

    let palette = options
        .palette
        .unwrap_or_else(|| build_global_vobsub_palette_iter(normalized.iter()));

    encode_normalized_vobsub_cues(normalized.iter(), palette, &options)
}

fn encode_normalized_vobsub_cues<'a>(
    cues: impl ExactSizeIterator<Item = &'a EncodeCue>,
    palette: [[u8; 3]; 16],
    options: &VobSubEncodeOptions,
) -> Result<RawVobSubTrack, EncodeError> {
    let mut packets = Vec::with_capacity(cues.len());
    for cue in cues {
        let Some((x, y, width, height, rgba)) = (if cue.regions.len() == 1 {
            prepare_single_region_bitmap(
                &cue.regions[0],
                options.screen_width,
                options.screen_height,
                options.even_height,
            )?
        } else {
            match composite_regions_to_rgba(
                &cue.regions,
                options.screen_width,
                options.screen_height,
            ) {
                Some(merged) => Some(prepare_cue_bitmap(
                    merged,
                    options.screen_height,
                    options.even_height,
                )?),
                None => None,
            }
        }) else {
            continue;
        };
        let duration_ms = cue.end_ms.saturating_sub(cue.start_ms).max(1);

        let quantized = quantize_vobsub_cue(
            &rgba,
            width,
            height,
            &palette,
            options.dither,
            options.allow_chg_colcon,
        );

        let colcon_bands = if options.allow_chg_colcon {
            quantized.colcon_bands.as_slice()
        } else {
            &[]
        };

        let spu = build_spu_packet(
            x,
            y,
            width,
            height,
            duration_ms,
            cue.forced,
            &quantized.indices,
            quantized.color_indices,
            quantized.alpha_values,
            colcon_bands,
            options.max_spu_bytes,
        )?;

        packets.push(RawVobSubPacket {
            start_ms: cue.start_ms,
            duration_ms,
            spu,
            forced: cue.forced,
        });
    }

    let codec_private = format_vobsub_codec_private(
        options.screen_width,
        options.screen_height,
        &palette,
    );

    Ok(RawVobSubTrack {
        codec_private,
        palette,
        language: normalize_idx_language(&options.language),
        packets,
    })
}

fn validate_options(options: &VobSubEncodeOptions) -> Result<(), EncodeError> {
    if options.screen_width == 0 || options.screen_height == 0 {
        return Err(EncodeError::InvalidDimensions {
            width: options.screen_width,
            height: options.screen_height,
            reason: "VobSub canvas dimensions must be > 0".to_string(),
        });
    }
    if options.screen_width > 4095 || options.screen_height > 4095 {
        return Err(EncodeError::InvalidDimensions {
            width: options.screen_width,
            height: options.screen_height,
            reason: "VobSub 12-bit coordinates support at most 4095x4095".to_string(),
        });
    }
    if options.track_index > 31 {
        return Err(EncodeError::InvalidConfig(format!(
            "VobSub track_index {} must be in 0..=31",
            options.track_index
        )));
    }
    if options.max_spu_bytes < 32 || options.max_spu_bytes > u16::MAX as usize {
        return Err(EncodeError::InvalidConfig(format!(
            "VobSub max_spu_bytes {} must be in 32..=65535",
            options.max_spu_bytes
        )));
    }
    Ok(())
}

/// Zero-copy / single-allocation fast path for a single-region VobSub cue:
/// finds tight non-transparent bounds directly on `region.pixels`, borrows the RGBA slice
/// with zero allocation when already tight and even-height-compliant, or performs a single
/// combined crop + even-height-pad + indexed-expansion copy.
fn prepare_single_region_bitmap(
    region: &EncodeRegion,
    screen_width: u16,
    screen_height: u16,
    even_height: bool,
) -> Result<Option<(u16, u16, u16, u16, Cow<'_, [u8]>)>, EncodeError> {
    let w = region.width as usize;
    let h = region.height as usize;
    if w == 0 || h == 0 {
        return Ok(None);
    }

    let eff_w = w.min((screen_width as usize).saturating_sub(region.x as usize));
    let eff_h = h.min((screen_height as usize).saturating_sub(region.y as usize));
    if eff_w == 0 || eff_h == 0 {
        return Ok(None);
    }

    let mut min_x = eff_w;
    let mut min_y = eff_h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;

    match &region.pixels {
        PixelBuffer::Rgba(buf) => {
            for y in 0..eff_h {
                let row = &buf[y * w * 4..(y * w + eff_w) * 4];
                for x in 0..eff_w {
                    if row[x * 4 + 3] != 0 {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                    }
                }
            }
        }
        PixelBuffer::Indexed { indices, palette } => {
            for y in 0..eff_h {
                let row = &indices[y * w..y * w + eff_w];
                for (x, &idx) in row.iter().enumerate() {
                    if palette.get(idx as usize).is_some_and(|c| c[3] != 0) {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                    }
                }
            }
        }
    }

    if min_x > max_x || min_y > max_y {
        return Ok(None);
    }

    let new_w = (max_x - min_x + 1) as u16;
    let new_h = (max_y - min_y + 1) as u16;
    let x = (region.x + min_x as u16).min(4095);
    let mut y = region.y + min_y as u16;
    let mut height = new_h;
    let mut pad_top = false;

    if even_height && (height == 1 || height % 2 == 1) {
        if (y as u32) + (height as u32) < screen_height as u32 {
            height += 1;
        } else if y > 0 {
            pad_top = true;
            y -= 1;
            height += 1;
        } else if screen_height < 2 {
            return Err(EncodeError::InvalidDimensions {
                width: new_w,
                height: screen_height,
                reason: "even_height requires screen_height >= 2".to_string(),
            });
        }
    }
    y = y.min(4095);

    // Zero-copy fast path: already RGBA, already tightly bounded, and no padding required.
    if let PixelBuffer::Rgba(buf) = &region.pixels {
        if min_x == 0
            && min_y == 0
            && new_w == region.width
            && new_h == region.height
            && height == new_h
            && !pad_top
        {
            return Ok(Some((x, y, new_w, height, Cow::Borrowed(buf.as_slice()))));
        }
    }

    let out_w = new_w as usize;
    let row_bytes = out_w * 4;
    let dst_row_offset = usize::from(pad_top);
    let mut out = vec![0u8; row_bytes * height as usize];

    match &region.pixels {
        PixelBuffer::Rgba(buf) => {
            for sy in min_y..=max_y {
                let src_start = (sy * w + min_x) * 4;
                let dst_start = (dst_row_offset + (sy - min_y)) * row_bytes;
                out[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&buf[src_start..src_start + row_bytes]);
            }
        }
        PixelBuffer::Indexed { indices, palette } => {
            for sy in min_y..=max_y {
                let dst_row = (dst_row_offset + (sy - min_y)) * row_bytes;
                let src_row = &indices[sy * w + min_x..sy * w + min_x + out_w];
                for (dx, &idx) in src_row.iter().enumerate() {
                    let color = palette.get(idx as usize).copied().unwrap_or([0, 0, 0, 0]);
                    let d_off = dst_row + dx * 4;
                    out[d_off..d_off + 4].copy_from_slice(&color);
                }
            }
        }
    }

    Ok(Some((x, y, new_w, height, Cow::Owned(out))))
}

/// Apply optional even-height padding (including `height == 1 -> 2`) while staying inside canvas.
fn prepare_cue_bitmap(
    region: EncodeRegion,
    screen_height: u16,
    even_height: bool,
) -> Result<(u16, u16, u16, u16, Cow<'static, [u8]>), EncodeError> {
    let mut x = region.x;
    let mut y = region.y;
    let width = region.width;
    let mut height = region.height;
    let mut rgba = match region.pixels {
        PixelBuffer::Rgba(buf) => buf,
        other => other.to_rgba(),
    };

    if even_height && (height == 1 || height % 2 == 1) {
        let row_bytes = width as usize * 4;
        if (y as u32) + (height as u32) < screen_height as u32 {
            // Append one transparent bottom row.
            rgba.resize(rgba.len() + row_bytes, 0);
            height += 1;
        } else if y > 0 {
            // At the bottom edge of canvas: shift up 1px and prepend transparent top row.
            let mut padded = vec![0u8; row_bytes + rgba.len()];
            padded[row_bytes..].copy_from_slice(&rgba);
            rgba = padded;
            y -= 1;
            height += 1;
        } else if screen_height < 2 {
            return Err(EncodeError::InvalidDimensions {
                width,
                height: screen_height,
                reason: "even_height requires screen_height >= 2".to_string(),
            });
        }
    }

    // Ensure 12-bit inclusive coordinates stay valid.
    x = x.min(4095);
    y = y.min(4095);
    Ok((x, y, width, height, Cow::Owned(rgba)))
}

/// Encode one interlaced field (even lines `start_row = 0` or odd lines `start_row = 1`)
/// using DVD-Video 2-bit MSB-nibble-first RLE.
pub fn encode_vobsub_rle_field(
    indices: &[u8],
    width: usize,
    height: usize,
    start_row: usize,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pending_hi: Option<u8> = None;

    let push_nibble = |nibble: u8, pending: &mut Option<u8>, buf: &mut Vec<u8>| {
        let n = nibble & 0x0F;
        if let Some(hi) = pending.take() {
            buf.push((hi << 4) | n);
        } else {
            *pending = Some(n);
        }
    };

    let mut y = start_row;
    while y < height {
        let row = &indices[y * width..(y + 1) * width];
        let mut x = 0usize;

        while x < width {
            let color = (row[x] & 0x03) as u16;
            let mut run = 1usize;
            while x + run < width && (row[x + run] & 0x03) as u16 == color {
                run += 1;
            }

            // EOL optimization: if this run reaches the end of the scanline and len >= 64
            // (or > 255), emit the 4-nibble EOL fill code `0x0000 | color`.
            if x + run == width && run >= 64 {
                push_nibble(0, &mut pending_hi, &mut out);
                push_nibble(0, &mut pending_hi, &mut out);
                push_nibble(0, &mut pending_hi, &mut out);
                push_nibble(color as u8, &mut pending_hi, &mut out);
                break;
            }

            let mut remaining = run;
            while remaining > 0 {
                let chunk = remaining.min(255) as u16;
                let code = (chunk << 2) | color;
                if chunk <= 3 {
                    // 1 nibble: LLCC (0x4..=0xF)
                    push_nibble(code as u8, &mut pending_hi, &mut out);
                } else if chunk <= 15 {
                    // 2 nibbles: 00LL LLCC (0x10..=0x3F)
                    push_nibble((code >> 4) as u8, &mut pending_hi, &mut out);
                    push_nibble(code as u8, &mut pending_hi, &mut out);
                } else if chunk <= 63 {
                    // 3 nibbles: 0000 LLLL LLCC (0x040..=0x0FF)
                    push_nibble((code >> 8) as u8, &mut pending_hi, &mut out);
                    push_nibble((code >> 4) as u8, &mut pending_hi, &mut out);
                    push_nibble(code as u8, &mut pending_hi, &mut out);
                } else {
                    // 4 nibbles: 0000 00LL LLLL LLCC (0x0100..=0x03FF)
                    push_nibble((code >> 12) as u8, &mut pending_hi, &mut out);
                    push_nibble((code >> 8) as u8, &mut pending_hi, &mut out);
                    push_nibble((code >> 4) as u8, &mut pending_hi, &mut out);
                    push_nibble(code as u8, &mut pending_hi, &mut out);
                }
                remaining -= chunk as usize;
            }

            x += run;
        }

        // Byte-align the end of every scanline by padding with a 0 nibble if odd nibble count.
        if let Some(hi) = pending_hi.take() {
            out.push(hi << 4);
        }

        y += 2;
    }

    out
}

/// Build a single complete DVD SubPicture Unit (SPU) packet.
#[allow(clippy::too_many_arguments)]
fn build_spu_packet(
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    duration_ms: u32,
    forced: bool,
    indices: &[u8],
    color_indices: [u8; 4],
    alpha_values: [u8; 4],
    colcon_bands: &[ColconBand],
    max_spu_bytes: usize,
) -> Result<Vec<u8>, EncodeError> {
    let even_field = encode_vobsub_rle_field(indices, width as usize, height as usize, 0);
    let odd_field = encode_vobsub_rle_field(indices, width as usize, height as usize, 1);

    let top_field_offset = 4usize;
    let bottom_field_offset = top_field_offset + even_field.len();
    let dcsq1_offset = bottom_field_offset + odd_field.len();

    // Pre-build DCSQ #1 command stream.
    let mut dcsq1_cmds = Vec::with_capacity(32);

    // 0x03 SET_COLOR: [(c3<<4)|c2, (c1<<4)|c0]
    dcsq1_cmds.push(0x03);
    dcsq1_cmds.push(((color_indices[3] & 0x0F) << 4) | (color_indices[2] & 0x0F));
    dcsq1_cmds.push(((color_indices[1] & 0x0F) << 4) | (color_indices[0] & 0x0F));

    // 0x04 SET_CONTR: [(a3<<4)|a2, (a1<<4)|a0]
    dcsq1_cmds.push(0x04);
    dcsq1_cmds.push(((alpha_values[3] & 0x0F) << 4) | (alpha_values[2] & 0x0F));
    dcsq1_cmds.push(((alpha_values[1] & 0x0F) << 4) | (alpha_values[0] & 0x0F));

    // 0x05 SET_DAREA: 12-bit inclusive [x1, x2, y1, y2]
    let x1 = x;
    let x2 = x + width - 1;
    let y1 = y;
    let y2 = y + height - 1;
    dcsq1_cmds.push(0x05);
    dcsq1_cmds.push((x1 >> 4) as u8);
    dcsq1_cmds.push((((x1 & 0x0F) << 4) | ((x2 >> 8) & 0x0F)) as u8);
    dcsq1_cmds.push((x2 & 0xFF) as u8);
    dcsq1_cmds.push((y1 >> 4) as u8);
    dcsq1_cmds.push((((y1 & 0x0F) << 4) | ((y2 >> 8) & 0x0F)) as u8);
    dcsq1_cmds.push((y2 & 0xFF) as u8);

    // 0x06 SET_DSPXA: top_field_offset (u16 BE), bottom_field_offset (u16 BE)
    if bottom_field_offset > u16::MAX as usize || dcsq1_offset > u16::MAX as usize {
        return Err(EncodeError::PayloadTooLarge {
            format: "VobSub SPU",
            size: dcsq1_offset + 28,
            limit: max_spu_bytes,
        });
    }
    dcsq1_cmds.push(0x06);
    dcsq1_cmds.extend_from_slice(&(top_field_offset as u16).to_be_bytes());
    dcsq1_cmds.extend_from_slice(&(bottom_field_offset as u16).to_be_bytes());

    // 0x00 FSTA_DSP (forced) or 0x01 STA_DSP (normal).
    // Placed before optional CHG_COLCON so decoders that skip/stop at 0x07 still have a valid
    // display start, coordinates, base palette, and field offsets.
    dcsq1_cmds.push(if forced { 0x00 } else { 0x01 });

    // Optional 0x07 CHG_COLCON (emitted ONLY when colcon_bands is non-empty).
    if !colcon_bands.is_empty() {
        append_chg_colcon(&mut dcsq1_cmds, x, y, colcon_bands);
    }

    // 0xFF CMD_END
    dcsq1_cmds.push(0xFF);

    let dcsq2_offset = dcsq1_offset + 4 + dcsq1_cmds.len();
    let total_spu_size = dcsq2_offset + 6; // DCSQ #2 is 6 bytes (STM + next + STP_DSP + CMD_END)

    if total_spu_size > max_spu_bytes || total_spu_size > u16::MAX as usize {
        return Err(EncodeError::PayloadTooLarge {
            format: "VobSub SPU",
            size: total_spu_size,
            limit: max_spu_bytes,
        });
    }

    // STM in 1024/90000 sec ticks (rounded, clamped to 1..=65535).
    // Note: integer `(stm * 1024) / 90` can never equal 5000 (439 -> 4994, 440 -> 5006),
    // cleanly avoiding VobSubParser's 5000ms sentinel.
    let stm = (((duration_ms as u64).saturating_mul(90) + 512) / 1024).clamp(1, 0xFFFF) as u16;

    let mut spu = Vec::with_capacity(total_spu_size);
    spu.extend_from_slice(&(total_spu_size as u16).to_be_bytes());
    spu.extend_from_slice(&(dcsq1_offset as u16).to_be_bytes());
    spu.extend_from_slice(&even_field);
    spu.extend_from_slice(&odd_field);

    // DCSQ #1 header: STM=0, next=dcsq2_offset
    spu.extend_from_slice(&0u16.to_be_bytes());
    spu.extend_from_slice(&(dcsq2_offset as u16).to_be_bytes());
    spu.extend_from_slice(&dcsq1_cmds);

    // DCSQ #2: STM=duration, self-ref next=dcsq2_offset, STP_DSP (0x02), CMD_END (0xFF)
    spu.extend_from_slice(&stm.to_be_bytes());
    spu.extend_from_slice(&(dcsq2_offset as u16).to_be_bytes());
    spu.push(0x02);
    spu.push(0xFF);

    debug_assert_eq!(spu.len(), total_spu_size);
    Ok(spu)
}

/// Append a DVD-spec `CHG_COLCON` (`0x07`) command using absolute display coordinates.
fn append_chg_colcon(out: &mut Vec<u8>, spu_x: u16, spu_y: u16, bands: &[ColconBand]) {
    let mut body = Vec::new();
    let mut emitted_any = false;

    for band in bands {
        if band.segments.is_empty() || band.end_row < band.start_row {
            continue;
        }
        // DVD spec allows up to 8 PX_CTLI changes per LN_CTLI band.
        let mut segs: Vec<_> = band.segments.iter().take(8).collect();
        segs.sort_by_key(|s| s.start_col);

        let abs_start_line = spu_y.saturating_add(band.start_row).min(0x0FFE);
        let abs_end_line = spu_y.saturating_add(band.end_row).min(0x0FFE);
        let num_changes = segs.len() as u32;

        // LN_CTLI (4 bytes BE): 0 (4b) | csln (12b) | n (4b) | ctln (12b)
        let ln_ctli: u32 = ((abs_start_line as u32 & 0x0FFF) << 16)
            | ((num_changes & 0x0F) << 12)
            | (abs_end_line as u32 & 0x0FFF);
        body.extend_from_slice(&ln_ctli.to_be_bytes());

        for seg in segs {
            let abs_start_col = spu_x.saturating_add(seg.start_col).min(0x0FFF);
            body.extend_from_slice(&abs_start_col.to_be_bytes());
            // SET_COLOR nibble order: [(c3<<4)|c2, (c1<<4)|c0]
            body.push(((seg.color_indices[3] & 0x0F) << 4) | (seg.color_indices[2] & 0x0F));
            body.push(((seg.color_indices[1] & 0x0F) << 4) | (seg.color_indices[0] & 0x0F));
            // SET_CONTR nibble order: [(a3<<4)|a2, (a1<<4)|a0]
            body.push(((seg.alpha_values[3] & 0x0F) << 4) | (seg.alpha_values[2] & 0x0F));
            body.push(((seg.alpha_values[1] & 0x0F) << 4) | (seg.alpha_values[0] & 0x0F));
        }

        emitted_any = true;
    }

    if !emitted_any {
        return;
    }

    // Mandatory 4-byte LN_CTLI terminator.
    body.extend_from_slice(&0x0FFF_FFFFu32.to_be_bytes());

    // Parameter size includes the 2-byte size field itself per DVD-Video spec.
    let param_size = (2 + body.len()) as u16;
    out.push(0x07);
    out.extend_from_slice(&param_size.to_be_bytes());
    out.extend_from_slice(&body);
}

/// Mux a `RawVobSubTrack` into a v7 `.idx` string and 2048-byte sector-aligned `.sub` bytes.
fn mux_raw_track_to_vobsub(raw: &RawVobSubTrack, track_index: u8) -> EncodedVobSub {
    let mut sub = Vec::with_capacity(raw.packets.len() * SUB_SECTOR_SIZE);
    let mut idx = String::with_capacity(512 + raw.packets.len() * 48);

    idx.push_str("# VobSub index file, v7 (do not modify this line!)\n\n");
    idx.push_str(&raw.codec_private);
    if !idx.ends_with('\n') {
        idx.push('\n');
    }
    let _ = writeln!(idx, "langidx: {track_index}\n");
    let _ = writeln!(idx, "id: {}, index: {track_index}", raw.language);

    let substream_id = 0x20u8 + (track_index & 0x1F);

    for pkt in &raw.packets {
        let filepos = sub.len();
        append_spu_as_mpeg2_sectors(&mut sub, pkt.start_ms, substream_id, &pkt.spu);
        let _ = writeln!(
            idx,
            "timestamp: {}, filepos: {:09x}",
            format_idx_timestamp(pkt.start_ms),
            filepos
        );
    }

    EncodedVobSub {
        idx,
        sub,
        palette: raw.palette,
    }
}

/// Packetize one raw SPU into one or more exact 2048-byte DVD MPEG-2 PS sectors.
fn append_spu_as_mpeg2_sectors(
    out: &mut Vec<u8>,
    start_ms: u32,
    substream_id: u8,
    spu: &[u8],
) {
    let pts_bytes = encode_pts_90k(start_ms as u64 * 90);
    let mut offset = 0usize;
    let mut is_first = true;

    while offset < spu.len() || is_first {
        let sector_start = out.len();
        out.extend_from_slice(&MPEG2_PACK_HEADER); // 14 bytes

        if is_first {
            // Sector 0 fixed overhead: 14 (pack) + 6 (PES start+len) + 3 (flags+hdr_len) + 5 (PTS) + 1 (substream) = 29 bytes
            const FIRST_BASE_OVERHEAD: usize = 29;
            let max_chunk = SUB_SECTOR_SIZE - FIRST_BASE_OVERHEAD; // 2019
            let chunk_len = (spu.len() - offset).min(max_chunk);
            let rem = SUB_SECTOR_SIZE - (FIRST_BASE_OVERHEAD + chunk_len);
            let stuffing = if (1..=5).contains(&rem) { rem } else { 0 };

            let pes_header_data_len = 5 + stuffing;
            let pes_length = 3 + pes_header_data_len + 1 + chunk_len;

            out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBD]);
            out.extend_from_slice(&(pes_length as u16).to_be_bytes());
            out.push(0x81); // MPEG-2 marker (10) + original=1
            out.push(0x80); // PTS present
            out.push(pes_header_data_len as u8);
            out.extend_from_slice(&pts_bytes);
            for _ in 0..stuffing {
                out.push(0xFF);
            }
            out.push(substream_id);
            out.extend_from_slice(&spu[offset..offset + chunk_len]);
            offset += chunk_len;

            if rem >= 6 {
                append_padding_stream(out, rem);
            }
            is_first = false;
        } else {
            // Continuation sector fixed overhead: 14 (pack) + 6 (PES start+len) + 3 (flags+hdr_len) + 1 (substream) = 24 bytes
            const CONT_BASE_OVERHEAD: usize = 24;
            let max_chunk = SUB_SECTOR_SIZE - CONT_BASE_OVERHEAD; // 2024
            let chunk_len = (spu.len() - offset).min(max_chunk);
            let rem = SUB_SECTOR_SIZE - (CONT_BASE_OVERHEAD + chunk_len);
            let stuffing = if (1..=5).contains(&rem) { rem } else { 0 };

            let pes_header_data_len = stuffing;
            let pes_length = 3 + pes_header_data_len + 1 + chunk_len;

            out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBD]);
            out.extend_from_slice(&(pes_length as u16).to_be_bytes());
            out.push(0x81);
            out.push(0x00); // No PTS/DTS on continuation sectors
            out.push(pes_header_data_len as u8);
            for _ in 0..stuffing {
                out.push(0xFF);
            }
            out.push(substream_id);
            out.extend_from_slice(&spu[offset..offset + chunk_len]);
            offset += chunk_len;

            if rem >= 6 {
                append_padding_stream(out, rem);
            }
        }

        debug_assert_eq!(out.len() - sector_start, SUB_SECTOR_SIZE);
    }
}

/// Append an MPEG-2 Padding Stream packet (`00 00 01 BE`) of exact total length `total_bytes >= 6`.
#[inline]
fn append_padding_stream(out: &mut Vec<u8>, total_bytes: usize) {
    debug_assert!(total_bytes >= 6);
    let pad_len = total_bytes - 6;
    out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBE]);
    out.extend_from_slice(&(pad_len as u16).to_be_bytes());
    out.resize(out.len() + pad_len, 0xFF);
}

/// Encode a 33-bit 90 kHz PTS into the 5-byte MPEG-2 PES timestamp format.
#[inline]
fn encode_pts_90k(pts_90k: u64) -> [u8; 5] {
    let pts = pts_90k & 0x1_FFFF_FFFF;
    [
        ((((pts >> 30) & 0x07) << 1) as u8) | 0x21,
        ((pts >> 22) & 0xFF) as u8,
        ((((pts >> 15) & 0x7F) << 1) as u8) | 0x01,
        ((pts >> 7) & 0xFF) as u8,
        (((pts & 0x7F) << 1) as u8) | 0x01,
    ]
}

/// Format stripped v7 `.idx` header suitable for Matroska `S_VOBSUB` `CodecPrivate`.
/// Contains no `#` comments, `langidx:`, `id:`, or `timestamp:` lines.
pub fn format_vobsub_codec_private(
    screen_width: u16,
    screen_height: u16,
    palette: &[[u8; 3]; 16],
) -> String {
    let mut out = String::with_capacity(320);
    let _ = writeln!(out, "size: {screen_width}x{screen_height}");
    out.push_str("org: 0, 0\n");
    out.push_str("scale: 100%, 100%\n");
    out.push_str("alpha: 100%\n");
    out.push_str("smooth: OFF\n");
    out.push_str("fadein/out: 0, 0\n");
    out.push_str("align: OFF at LEFT TOP\n");
    out.push_str("time offset: 0\n");
    out.push_str("forced subs: OFF\n");
    out.push_str("palette: ");
    for (i, [r, g, b]) in palette.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{r:02x}{g:02x}{b:02x}");
    }
    out.push('\n');
    out.push_str("custom colors: OFF, tridx: 0000, colors: 000000, 000000, 000000, 000000\n");
    out
}

/// Format millisecond timestamp as `HH:MM:SS:mmm`.
fn format_idx_timestamp(timestamp_ms: u32) -> String {
    let hours = timestamp_ms / 3_600_000;
    let minutes = (timestamp_ms % 3_600_000) / 60_000;
    let seconds = (timestamp_ms % 60_000) / 1_000;
    let millis = timestamp_ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}:{millis:03}")
}

/// Normalize language string to a 2-letter ISO 639-1 code (or `"--"` if unknown) for `.idx`.
fn normalize_idx_language(lang: &str) -> String {
    let trimmed = lang.trim().to_ascii_lowercase();
    if trimmed == "--" {
        return "--".to_string();
    }
    // Strip BCP-47 subtag if passed (e.g. "en-US" -> "en")
    let primary = trimmed.split(['-', '_']).next().unwrap_or("");
    if primary.len() == 2 && primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return primary.to_string();
    }
    match primary {
        "eng" => "en".to_string(),
        "jpn" => "ja".to_string(),
        "fra" | "fre" => "fr".to_string(),
        "deu" | "ger" => "de".to_string(),
        "spa" => "es".to_string(),
        "ita" => "it".to_string(),
        "por" => "pt".to_string(),
        "rus" => "ru".to_string(),
        "zho" | "chi" => "zh".to_string(),
        "kor" => "ko".to_string(),
        "ara" => "ar".to_string(),
        "nld" | "dut" => "nl".to_string(),
        "pol" => "pl".to_string(),
        "swe" => "sv".to_string(),
        "nor" => "no".to_string(),
        "dan" => "da".to_string(),
        "fin" => "fi".to_string(),
        "ces" | "cze" => "cs".to_string(),
        "tur" => "tr".to_string(),
        "und" | "" => "--".to_string(),
        other if other.len() >= 2 && other.bytes().all(|b| b.is_ascii_alphabetic()) => {
            other[..2].to_string()
        }
        _ => "--".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::EncodeRegion;
    use crate::vobsub::VobSubParser;
    use std::collections::HashSet;

    fn solid_rgba(w: u16, h: u16, color: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..(w as usize * h as usize) {
            out.extend_from_slice(&color);
        }
        out
    }

    #[test]
    fn roundtrip_single_and_multi_cue_vobsub_exact_pixels() {
        // Cue 1: white rectangle with black outline on transparent background (3 visible colors).
        let (w, h) = (32u16, 16u16);
        let mut rgba1 = vec![0u8; w as usize * h as usize * 4];
        for y in 2..14usize {
            for x in 2..30usize {
                let is_border = y == 2 || y == 13 || x == 2 || x == 29;
                let px = if is_border {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                };
                let off = (y * w as usize + x) * 4;
                rgba1[off..off + 4].copy_from_slice(&px);
            }
        }
        // Cue 2: semi-transparent yellow block (alpha = 136 = 8*17).
        let rgba2 = solid_rgba(24, 12, [255, 220, 0, 136]);

        let cues = vec![
            EncodeCue::new(1000, 3500, vec![EncodeRegion::from_rgba(100, 380, w, h, rgba1.clone())]),
            EncodeCue::new(5000, 7200, vec![EncodeRegion::from_rgba(200, 400, 24, 12, rgba2.clone())]),
        ];

        let mut enc = VobSubEncoder::new(VobSubEncodeOptions::default());
        for cue in cues {
            enc.add_cue(cue);
        }
        let encoded = enc.finish().expect("encode_vobsub should succeed");

        assert!(encoded.idx.starts_with("# VobSub index file, v7"));
        assert!(encoded.idx.contains("size: 720x480"));
        assert!(encoded.idx.contains("id: en, index: 0"));
        assert_eq!(encoded.sub.len() % SUB_SECTOR_SIZE, 0);

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub.clone());
        parser.set_deband_enabled(false);

        assert_eq!(parser.count(), 2);
        assert_eq!(parser.screen_width(), 720);
        assert_eq!(parser.screen_height(), 480);
        assert_eq!(parser.language(), "en");
        assert_eq!(parser.get_cue_start_time(0), 1000.0);
        assert!((parser.get_cue_end_time(0) - 3500.0).abs() <= 15.0);
        assert_eq!(parser.get_cue_start_time(1), 5000.0);
        assert!((parser.get_cue_end_time(1) - 7200.0).abs() <= 15.0);

        // Exact pixel verification on trimmed Cue 1 (28x12 at 102, 382).
        let f0 = parser.render_at_index(0).expect("render cue 0");
        assert_eq!((f0.x, f0.y, f0.width, f0.height), (102, 382, 28, 12));
        for y in 0..12usize {
            for x in 0..28usize {
                let off = (y * 28 + x) * 4;
                let got = &f0.rgba[off..off + 4];
                let is_border = y == 0 || y == 11 || x == 0 || x == 27;
                let expected = if is_border {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                };
                assert_eq!(got, expected, "pixel mismatch at ({x}, {y})");
            }
        }

        // Exact pixel verification on Cue 2.
        let f1 = parser.render_at_index(1).expect("render cue 1");
        assert_eq!((f1.x, f1.y, f1.width, f1.height), (200, 400, 24, 12));
        for px in f1.rgba.chunks_exact(4) {
            assert_eq!(px, [255, 220, 0, 136]);
        }

        // Verify load_from_sub_only also indexes all cues accurately.
        let mut sub_only = VobSubParser::new();
        sub_only.load_from_sub_only(encoded.sub);
        assert_eq!(sub_only.count(), 2);
        assert_eq!(sub_only.get_cue_start_time(0), 1000.0);
        assert_eq!(sub_only.get_cue_start_time(1), 5000.0);
    }

    #[test]
    fn roundtrip_chg_colcon_multi_band_decodes_more_than_4_colors() {
        // Vertical 2-band cue with 6 distinct opaque colors (3 in top rows, 3 in bottom rows).
        let (w, h) = (24u16, 16u16);
        let top_palette = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let bot_palette = [[255, 255, 0, 255], [0, 255, 255, 255], [255, 0, 255, 255]];

        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            let pal = if y < 8 { &top_palette } else { &bot_palette };
            for x in 0..w as usize {
                rgba.extend_from_slice(&pal[(x / 8) % 3]);
            }
        }

        let cue = EncodeCue::new(
            2000,
            4500,
            vec![EncodeRegion::from_rgba(40, 120, w, h, rgba.clone())],
        );

        let encoded = encode_vobsub(&[cue], VobSubEncodeOptions::default())
            .expect("multi-color CHG_COLCON encode should succeed");

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);

        let frame = parser.render_at_index(0).expect("render CHG_COLCON cue");
        assert_eq!((frame.x, frame.y, frame.width, frame.height), (40, 120, w, h));

        let distinct: HashSet<[u8; 4]> = frame
            .rgba
            .chunks_exact(4)
            .map(|c| [c[0], c[1], c[2], c[3]])
            .collect();
        assert!(
            distinct.len() >= 6,
            "expected >= 6 distinct decoded colors via CHG_COLCON, got {}",
            distinct.len()
        );
        assert_eq!(frame.rgba, rgba, "CHG_COLCON round-trip should be pixel-exact");
    }

    #[test]
    fn roundtrip_chg_colcon_horizontal_split_decodes_more_than_4_colors() {
        // Horizontal left/right split with 6 distinct colors on the same rows.
        // Unique B-channel range (0..=255 > R/G ranges) makes row median-cut deterministic
        // so all rows merge into one vertical band and trigger horizontal CHG_COLCON splitting.
        let (w, h) = (32u16, 4u16);
        let c_l1 = [200, 20, 0, 255];
        let c_l2 = [20, 200, 40, 255];
        let c_l3 = [40, 60, 255, 255];
        let c_r1 = [200, 180, 20, 255];
        let c_r2 = [20, 190, 160, 255];
        let c_r3 = [180, 30, 220, 255];

        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for _y in 0..h as usize {
            for x in 0..w as usize {
                let c = match x {
                    0..=5 => c_l1,
                    6..=10 => c_l2,
                    11..=15 => c_l3,
                    16..=21 => c_r1,
                    22..=26 => c_r2,
                    _ => c_r3,
                };
                rgba.extend_from_slice(&c);
            }
        }

        let cue = EncodeCue::new(
            1500,
            3000,
            vec![EncodeRegion::from_rgba(60, 200, w, h, rgba.clone())],
        );

        let encoded = encode_vobsub(&[cue], VobSubEncodeOptions::default())
            .expect("horizontal CHG_COLCON encode should succeed");

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);

        let frame = parser.render_at_index(0).expect("render horizontal CHG_COLCON");
        let distinct: HashSet<[u8; 4]> = frame
            .rgba
            .chunks_exact(4)
            .map(|c| [c[0], c[1], c[2], c[3]])
            .collect();
        assert_eq!(distinct.len(), 6);
        assert_eq!(frame.rgba, rgba);
    }

    #[test]
    fn roundtrip_multi_sector_spu_over_2019_bytes() {
        // Create a noisy 200x60 3-color checkerboard-like pattern that exceeds 2019 bytes of RLE.
        let (w, h) = (200u16, 60u16);
        let colors = [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
        ];
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        let mut lcg = 0x1234_5678u32;
        for y in 0..h as usize {
            for x in 0..w as usize {
                lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let idx = if y == 0 || y == h as usize - 1 || x == 0 || x == w as usize - 1 {
                    1 // ensure tight bounds don't trim
                } else {
                    ((lcg >> 24) as usize) & 3
                };
                rgba.extend_from_slice(&colors[idx]);
            }
        }

        let cue = EncodeCue::new(
            500,
            4000,
            vec![EncodeRegion::from_rgba(10, 20, w, h, rgba.clone())],
        );

        let raw = encode_vobsub_raw_track(std::slice::from_ref(&cue), VobSubEncodeOptions::default())
            .expect("raw track encode");
        assert!(
            raw.packets[0].spu.len() > 2019,
            "test bitmap must produce multi-sector SPU (>2019 B), got {} B",
            raw.packets[0].spu.len()
        );

        let encoded = encode_vobsub(&[cue], VobSubEncodeOptions::default()).expect("vobsub encode");
        assert!(encoded.sub.len() >= SUB_SECTOR_SIZE * 2);
        assert_eq!(encoded.sub.len() % SUB_SECTOR_SIZE, 0);

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);

        let frame = parser.render_at_index(0).expect("render multi-sector cue");
        assert_eq!((frame.x, frame.y, frame.width, frame.height), (10, 20, w, h));
        assert_eq!(frame.rgba, rgba);
    }

    #[test]
    fn even_height_pads_height_one_and_odd_heights() {
        let rgba = solid_rgba(16, 1, [255, 255, 255, 255]);
        let cue = EncodeCue::new(0, 1500, vec![EncodeRegion::from_rgba(10, 479, 16, 1, rgba)]);
        let encoded = encode_vobsub(&[cue], VobSubEncodeOptions::default()).expect("encode");

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);

        let frame = parser.render_at_index(0).expect("render");
        assert_eq!(frame.height, 2);
        assert_eq!(frame.y, 478); // shifted up 1px at bottom edge
    }

    #[test]
    fn rejects_spu_exceeding_max_spu_bytes() {
        let rgba = solid_rgba(16, 4, [255, 255, 255, 255]);
        let cue = EncodeCue::new(0, 1000, vec![EncodeRegion::from_rgba(0, 0, 16, 4, rgba)]);
        let opts = VobSubEncodeOptions {
            max_spu_bytes: 32,
            ..Default::default()
        };
        let err = encode_vobsub(&[cue], opts).unwrap_err();
        assert!(matches!(err, EncodeError::PayloadTooLarge { .. }));
    }

    #[test]
    fn pes_stuffing_boundary_remainders_1_to_6_all_align_to_2048() {
        // Test SPU sizes around 2019 - 6 ..= 2019 to exercise rem = 0, 1, 2, 3, 4, 5, 6!
        for spu_len in 2012..=2025 {
            let mut sub = Vec::new();
            let mut spu = vec![0xAA; spu_len];
            spu[0..2].copy_from_slice(&(spu_len as u16).to_be_bytes());
            append_spu_as_mpeg2_sectors(&mut sub, 1234, 0x20, &spu);
            assert_eq!(
                sub.len() % SUB_SECTOR_SIZE,
                0,
                "spu_len={spu_len} did not align to 2048-byte sectors"
            );
        }
    }

    #[test]
    fn codec_private_strips_forbidden_idx_directives() {
        let palette = [[0u8; 3]; 16];
        let cp = format_vobsub_codec_private(720, 480, &palette);
        assert!(cp.contains("size: 720x480"));
        assert!(cp.contains("palette: 000000, "));
        assert!(!cp.contains('#'));
        assert!(!cp.contains("langidx:"));
        assert!(!cp.contains("id:"));
        assert!(!cp.contains("timestamp:"));
    }

    #[test]
    fn wide_runs_over_255_and_eol_optimization_roundtrip_exact() {
        // Width 600: 300px white, 20px red, 280px blue (tests >255 mid-line split + >=64 EOL code).
        let (w, h) = (600u16, 4u16);
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..h as usize {
            for x in 0..w as usize {
                let px = if x < 300 {
                    [255, 255, 255, 255]
                } else if x < 320 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                rgba.extend_from_slice(&px);
            }
        }
        let cue = EncodeCue::new(1000, 2500, vec![EncodeRegion::from_rgba(60, 400, w, h, rgba.clone())]);
        let encoded = encode_vobsub(&[cue], VobSubEncodeOptions::default()).expect("encode wide");

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);
        let frame = parser.render_at_index(0).expect("render wide");
        assert_eq!((frame.x, frame.y, frame.width, frame.height), (60, 400, w, h));
        assert_eq!(frame.rgba, rgba);
    }

    #[test]
    fn forced_flag_emits_fsta_dsp_and_allow_chg_colcon_false_suppresses_0x07() {
        // 6-color cue with forced=true and allow_chg_colcon=false.
        let (w, h) = (12u16, 4u16);
        let colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
        ];
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let idx = if y < 2 { (x / 4) % 3 } else { 3 + ((x / 4) % 3) };
                rgba.extend_from_slice(&colors[idx]);
            }
        }
        let mut cue = EncodeCue::new(1000, 3000, vec![EncodeRegion::from_rgba(0, 0, w, h, rgba)]);
        cue.forced = true;

        let raw = encode_vobsub_raw_track(
            &[cue],
            VobSubEncodeOptions {
                allow_chg_colcon: false,
                ..Default::default()
            },
        )
        .expect("encode raw");

        let spu = &raw.packets[0].spu;
        let dcsq1 = u16::from_be_bytes([spu[2], spu[3]]) as usize;
        let dcsq2 = u16::from_be_bytes([spu[dcsq1 + 2], spu[dcsq1 + 3]]) as usize;
        // Standard 22-byte DCSQ #1 without CHG_COLCON: header(4)+SET_COLOR(3)+SET_CONTR(3)+SET_DAREA(7)+SET_DSPXA(5)+FSTA_DSP(1)+CMD_END(1) = 24
        assert_eq!(dcsq2 - dcsq1, 24);
        // Command before 0xFF must be FSTA_DSP (0x00), not STA_DSP (0x01).
        assert_eq!(spu[dcsq2 - 2], 0x00);
        assert_eq!(spu[dcsq2 - 1], 0xFF);
        assert!(raw.packets[0].forced);
    }

    #[test]
    fn single_region_zero_copy_and_trimmed_paths_roundtrip_exact() {
        // 1. Already tightly cropped even-height RGBA (borrows with zero copy!).
        let tight_rgba = solid_rgba(24, 8, [255, 255, 255, 255]);
        let tight_region = EncodeRegion::from_rgba(40, 300, 24, 8, tight_rgba.clone());
        let (_, _, w, h, borrowed) =
            prepare_single_region_bitmap(&tight_region, 720, 480, true)
                .unwrap()
                .unwrap();
        assert_eq!((w, h), (24, 8));
        assert!(matches!(borrowed, Cow::Borrowed(_)));

        // 2. Region with transparent margins + odd visible height (single combined crop+pad).
        let mut padded_rgba = vec![0u8; 20 * 10 * 4];
        for y in 2..7usize {
            for x in 3..15usize {
                let off = (y * 20 + x) * 4;
                padded_rgba[off..off + 4].copy_from_slice(&[255, 220, 0, 255]);
            }
        }
        let cue_padded = EncodeCue::new(
            1000,
            2500,
            vec![EncodeRegion::from_rgba(100, 200, 20, 10, padded_rgba)],
        );

        // 3. Fully transparent single region is skipped cleanly.
        let cue_empty = EncodeCue::new(
            3000,
            4000,
            vec![EncodeRegion::from_rgba(0, 0, 16, 16, vec![0u8; 16 * 16 * 4])],
        );

        let encoded = encode_vobsub(
            &[
                EncodeCue::new(0, 800, vec![tight_region]),
                cue_padded,
                cue_empty,
            ],
            VobSubEncodeOptions::default(),
        )
        .expect("vobsub single-region encode");

        let mut parser = VobSubParser::new();
        parser.load_from_data(&encoded.idx, encoded.sub);
        parser.set_deband_enabled(false);
        assert_eq!(parser.count(), 2);

        let f0 = parser.render_at_index(0).expect("tight cue renders");
        assert_eq!((f0.x, f0.y, f0.width, f0.height), (40, 300, 24, 8));
        assert_eq!(f0.rgba, tight_rgba);

        let f1 = parser.render_at_index(1).expect("trimmed odd-height cue renders");
        assert_eq!((f1.x, f1.y, f1.width, f1.height), (103, 202, 12, 6)); // 5px trimmed + 1 even pad
        assert_eq!(&f1.rgba[0..4], &[255, 220, 0, 255]);
        assert_eq!(f1.rgba[(5 * 12) * 4 + 3], 0); // padded bottom row is transparent
    }
}
