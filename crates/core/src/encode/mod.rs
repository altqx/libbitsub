//! Graphical subtitle encoding for Blu-ray PGS, VobSub (`.idx`/`.sub`),
//! Matroska `.mks` (`S_VOBSUB`), and DVB-SUB (ETSI EN 300 743).

pub mod dvb;
pub mod mks;
pub mod pgs;
pub mod quantize;
pub mod vobsub;

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;

pub use dvb::*;
pub use mks::*;
pub use pgs::*;
pub use quantize::*;
pub use vobsub::*;

/// Structured error type returned by graphical subtitle encoders and text rasterizers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// Canvas width or height is zero or exceeds the format limit.
    InvalidDimensions { width: u16, height: u16, reason: String },
    /// A region or cue has invalid geometry or mismatched pixel buffer length.
    InvalidRegion(String),
    /// Cue start/end timestamps are invalid or reversed.
    InvalidTiming(String),
    /// Overlapping cues were provided while `TimelineMode::RejectOverlaps` is active.
    OverlappingCues {
        cue_index: usize,
        prev_end_ms: u32,
        next_start_ms: u32,
    },
    /// Encoded payload exceeds a hard binary format limit (e.g. 64 KiB DVD SPU).
    PayloadTooLarge {
        format: &'static str,
        size: usize,
        limit: usize,
    },
    /// Invalid option or encoder configuration.
    InvalidConfig(String),
    /// Text parsing or font/rasterization error.
    TextError(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions {
                width,
                height,
                reason,
            } => write!(f, "invalid dimensions {width}x{height}: {reason}"),
            Self::InvalidRegion(msg) => write!(f, "invalid region: {msg}"),
            Self::InvalidTiming(msg) => write!(f, "invalid timing: {msg}"),
            Self::OverlappingCues {
                cue_index,
                prev_end_ms,
                next_start_ms,
            } => write!(
                f,
                "overlapping cue at index {cue_index}: starts at {next_start_ms}ms before previous cue ends at {prev_end_ms}ms"
            ),
            Self::PayloadTooLarge {
                format,
                size,
                limit,
            } => write!(
                f,
                "{format} payload size {size} exceeds format limit {limit}"
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid encoder config: {msg}"),
            Self::TextError(msg) => write!(f, "text subtitle error: {msg}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// YCbCr color matrix selection for PGS and DVB-SUB palette encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMatrix {
    /// Spec-compliant default: BT.709 limited for PGS HD (`height > 576`),
    /// BT.601 limited for PGS SD (`height <= 576`) and DVB-SUB.
    #[default]
    Auto,
    /// ITU-R BT.709 studio/limited range (`Y ∈ [16, 235]`, `Cb/Cr ∈ [16, 240]`).
    Bt709Limited,
    /// ITU-R BT.601 studio/limited range (`Y ∈ [16, 235]`, `Cb/Cr ∈ [16, 240]`).
    Bt601Limited,
    /// Full-range BT.601 (`0..=255`), matching `libbitsub`'s legacy decoder matrix.
    Bt601Full,
}

impl ColorMatrix {
    /// Resolve `Auto` for PGS based on canvas height (`> 576` => BT.709 limited, else BT.601 limited).
    #[inline]
    pub fn resolve_pgs(self, screen_height: u16) -> Self {
        match self {
            Self::Auto => {
                if screen_height > 576 {
                    Self::Bt709Limited
                } else {
                    Self::Bt601Limited
                }
            }
            other => other,
        }
    }

    /// Resolve `Auto` for DVB-SUB (ETSI EN 300 743 Clause 7.2.4 mandates BT.601 limited).
    #[inline]
    pub fn resolve_dvb(self) -> Self {
        match self {
            Self::Auto => Self::Bt601Limited,
            other => other,
        }
    }
}

/// Convert RGB to `(Y, Cb, Cr)` using the specified matrix.
#[inline]
pub fn rgb_to_ycbcr(r: u8, g: u8, b: u8, matrix: ColorMatrix) -> (u8, u8, u8) {
    let rf = r as f64;
    let gf = g as f64;
    let bf = b as f64;

    match matrix {
        ColorMatrix::Bt709Limited => {
            let y = (16.0 + (0.2126 * rf + 0.7152 * gf + 0.0722 * bf) * (219.0 / 255.0))
                .round()
                .clamp(16.0, 235.0) as u8;
            let cb = (128.0 + (-0.1146 * rf - 0.3854 * gf + 0.5000 * bf) * (224.0 / 255.0))
                .round()
                .clamp(16.0, 240.0) as u8;
            let cr = (128.0 + (0.5000 * rf - 0.4542 * gf - 0.0458 * bf) * (224.0 / 255.0))
                .round()
                .clamp(16.0, 240.0) as u8;
            (y, cb, cr)
        }
        ColorMatrix::Bt601Limited | ColorMatrix::Auto => {
            let y = (16.0 + (0.2990 * rf + 0.5870 * gf + 0.1140 * bf) * (219.0 / 255.0))
                .round()
                .clamp(16.0, 235.0) as u8;
            let cb = (128.0 + (-0.1687 * rf - 0.3313 * gf + 0.5000 * bf) * (224.0 / 255.0))
                .round()
                .clamp(16.0, 240.0) as u8;
            let cr = (128.0 + (0.5000 * rf - 0.4187 * gf - 0.0813 * bf) * (224.0 / 255.0))
                .round()
                .clamp(16.0, 240.0) as u8;
            (y, cb, cr)
        }
        ColorMatrix::Bt601Full => {
            let y = (0.2990 * rf + 0.5870 * gf + 0.1140 * bf)
                .round()
                .clamp(0.0, 255.0) as u8;
            let cb = (128.0 - 0.168736 * rf - 0.331264 * gf + 0.5000 * bf)
                .round()
                .clamp(0.0, 255.0) as u8;
            let cr = (128.0 + 0.5000 * rf - 0.418688 * gf - 0.081312 * bf)
                .round()
                .clamp(0.0, 255.0) as u8;
            (y, cb, cr)
        }
    }
}

/// Convert RGBA to DVB-SUB CLUT `(Y, Cr, Cb, T)` respecting ETSI EN 300 743 Clause 7.2.4:
/// - Fully transparent (`a == 0`) encodes `(0, 0, 0, 0)` (since `Y == 0` signals full transparency).
/// - Any visible pixel (`a > 0`) guarantees `Y >= 1` and `T = 255 - a`.
#[inline]
pub fn rgba_to_dvb_ycrcbt(r: u8, g: u8, b: u8, a: u8, matrix: ColorMatrix) -> (u8, u8, u8, u8) {
    if a == 0 {
        return (0, 0, 0, 0);
    }
    let resolved = matrix.resolve_dvb();
    let (mut y, cb, cr) = rgb_to_ycbcr(r, g, b, resolved);
    if y == 0 {
        y = 1;
    }
    let t = 255u8.saturating_sub(a);
    (y, cr, cb, t)
}

/// Dithering mode applied during color quantization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DitherMode {
    /// No dithering (default: produces crisp text strokes and optimal RLE compression).
    #[default]
    None,
    /// Floyd-Steinberg error diffusion (opt-in for photographic/gradient graphics).
    FloydSteinberg,
}

/// Strategy for handling cues with overlapping `[start_ms, end_ms)` intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineMode {
    /// Automatically slice overlapping cues at every start/end boundary and
    /// composite simultaneously visible cues onto each sub-interval.
    #[default]
    FlattenOverlaps,
    /// Reject overlapping cues with `EncodeError::OverlappingCues`.
    RejectOverlaps,
}

/// Pixel payload of an `EncodeRegion`: either unpremultiplied RGBA or pre-indexed with palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixelBuffer {
    /// Unpremultiplied RGBA bytes (`width * height * 4`).
    Rgba(Vec<u8>),
    /// Pre-indexed pixel bytes (`width * height`) referencing `palette` entries `[R, G, B, A]`.
    Indexed {
        indices: Vec<u8>,
        palette: Vec<[u8; 4]>,
    },
}

impl PixelBuffer {
    /// Validate that the buffer length matches `width * height`.
    pub fn validate(&self, width: u16, height: u16) -> Result<(), EncodeError> {
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| EncodeError::InvalidRegion("pixel count overflow".to_string()))?;
        match self {
            Self::Rgba(buf) => {
                let expected = pixels.checked_mul(4).ok_or_else(|| {
                    EncodeError::InvalidRegion("RGBA byte count overflow".to_string())
                })?;
                if buf.len() != expected {
                    return Err(EncodeError::InvalidRegion(format!(
                        "RGBA buffer length {} does not match {}x{} ({} bytes)",
                        buf.len(),
                        width,
                        height,
                        expected
                    )));
                }
            }
            Self::Indexed { indices, palette } => {
                if indices.len() != pixels {
                    return Err(EncodeError::InvalidRegion(format!(
                        "indexed buffer length {} does not match {}x{} ({} pixels)",
                        indices.len(),
                        width,
                        height,
                        pixels
                    )));
                }
                if palette.is_empty() || palette.len() > 256 {
                    return Err(EncodeError::InvalidRegion(format!(
                        "indexed palette length {} must be in 1..=256",
                        palette.len()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Expand this buffer to unpremultiplied RGBA (`width * height * 4`).
    pub fn to_rgba(&self) -> Vec<u8> {
        match self {
            Self::Rgba(buf) => buf.clone(),
            Self::Indexed { indices, palette } => {
                let mut out = Vec::with_capacity(indices.len() * 4);
                for &idx in indices {
                    let color = palette.get(idx as usize).copied().unwrap_or([0, 0, 0, 0]);
                    out.extend_from_slice(&color);
                }
                out
            }
        }
    }

    /// True if every pixel in this buffer has `alpha == 0`.
    pub fn is_fully_transparent(&self) -> bool {
        match self {
            Self::Rgba(buf) => buf.chunks_exact(4).all(|px| px[3] == 0),
            Self::Indexed { indices, palette } => indices
                .iter()
                .all(|&i| palette.get(i as usize).map_or(true, |c| c[3] == 0)),
        }
    }
}

/// A single positioned bitmap region within a cue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeRegion {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub pixels: PixelBuffer,
}

impl EncodeRegion {
    /// Construct a positioned RGBA region.
    pub fn from_rgba(x: u16, y: u16, width: u16, height: u16, rgba: Vec<u8>) -> Self {
        Self {
            x,
            y,
            width,
            height,
            pixels: PixelBuffer::Rgba(rgba),
        }
    }

    /// Construct a positioned pre-indexed region with an explicit RGBA palette.
    pub fn from_indexed(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        indices: Vec<u8>,
        palette: Vec<[u8; 4]>,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
            pixels: PixelBuffer::Indexed { indices, palette },
        }
    }

    /// Validate region bounds against `screen_width` x `screen_height` and buffer length.
    pub fn validate(&self, screen_width: u16, screen_height: u16) -> Result<(), EncodeError> {
        if self.width == 0 || self.height == 0 {
            return Err(EncodeError::InvalidRegion(
                "region width and height must be > 0".to_string(),
            ));
        }
        if (self.x as u32) + (self.width as u32) > screen_width as u32
            || (self.y as u32) + (self.height as u32) > screen_height as u32
        {
            return Err(EncodeError::InvalidRegion(format!(
                "region ({}, {}, {}x{}) exceeds canvas {}x{}",
                self.x, self.y, self.width, self.height, screen_width, screen_height
            )));
        }
        self.pixels.validate(self.width, self.height)
    }

    /// Tightly crop transparent margins from this region. Returns `None` if fully transparent.
    pub fn trim_transparent(&self) -> Option<EncodeRegion> {
        let w = self.width as usize;
        let h = self.height as usize;
        if w == 0 || h == 0 {
            return None;
        }

        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;

        match &self.pixels {
            PixelBuffer::Rgba(buf) => {
                for y in 0..h {
                    let row = &buf[y * w * 4..(y + 1) * w * 4];
                    for x in 0..w {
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
                for y in 0..h {
                    let row = &indices[y * w..(y + 1) * w];
                    for (x, &idx) in row.iter().enumerate() {
                        if palette.get(idx as usize).map_or(false, |c| c[3] != 0) {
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
            return None;
        }

        let new_w = (max_x - min_x + 1) as u16;
        let new_h = (max_y - min_y + 1) as u16;
        let new_x = self.x + min_x as u16;
        let new_y = self.y + min_y as u16;

        let new_pixels = match &self.pixels {
            PixelBuffer::Rgba(buf) => {
                let mut out = Vec::with_capacity(new_w as usize * new_h as usize * 4);
                for y in min_y..=max_y {
                    let start = (y * w + min_x) * 4;
                    let end = start + new_w as usize * 4;
                    out.extend_from_slice(&buf[start..end]);
                }
                PixelBuffer::Rgba(out)
            }
            PixelBuffer::Indexed { indices, palette } => {
                let mut out = Vec::with_capacity(new_w as usize * new_h as usize);
                for y in min_y..=max_y {
                    let start = y * w + min_x;
                    let end = start + new_w as usize;
                    out.extend_from_slice(&indices[start..end]);
                }
                PixelBuffer::Indexed {
                    indices: out,
                    palette: palette.clone(),
                }
            }
        };

        Some(EncodeRegion {
            x: new_x,
            y: new_y,
            width: new_w,
            height: new_h,
            pixels: new_pixels,
        })
    }

    /// True if two regions have any overlapping screen pixels.
    #[inline]
    pub fn overlaps(&self, other: &Self) -> bool {
        let ax1 = self.x as u32;
        let ay1 = self.y as u32;
        let ax2 = ax1 + self.width as u32;
        let ay2 = ay1 + self.height as u32;
        let bx1 = other.x as u32;
        let by1 = other.y as u32;
        let bx2 = bx1 + other.width as u32;
        let by2 = by1 + other.height as u32;
        ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2
    }
}

/// Optional fade metadata attached to a cue so PGS encoders can emit lightweight
/// palette-only fade updates (`palette_update_flag = 0x80`) instead of re-encoding bitmaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FadeSpec {
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
}

/// A single timed subtitle cue containing zero or more positioned bitmap regions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeCue {
    /// Presentation start time in milliseconds.
    pub start_ms: u32,
    /// Presentation end time in milliseconds (must be `> start_ms`).
    pub end_ms: u32,
    /// Positioned bitmap regions displayed during `[start_ms, end_ms)`.
    pub regions: Vec<EncodeRegion>,
    /// Whether this cue is marked as forced (`forced_on_flag` in PGS, `FSTA_DSP` in VobSub).
    pub forced: bool,
    /// Optional fade-in/fade-out hint for PGS palette-only fade optimization.
    pub fade: Option<FadeSpec>,
}

impl EncodeCue {
    /// Construct a cue with one or more regions.
    pub fn new(start_ms: u32, end_ms: u32, regions: Vec<EncodeRegion>) -> Self {
        Self {
            start_ms,
            end_ms,
            regions,
            forced: false,
            fade: None,
        }
    }

    /// Validate cue timing and every region's geometry.
    pub fn validate(&self, screen_width: u16, screen_height: u16) -> Result<(), EncodeError> {
        if self.end_ms <= self.start_ms {
            return Err(EncodeError::InvalidTiming(format!(
                "cue end_ms ({}) must be greater than start_ms ({})",
                self.end_ms, self.start_ms
            )));
        }
        for region in &self.regions {
            region.validate(screen_width, screen_height)?;
        }
        Ok(())
    }
}

/// Alpha-composite `src` (unpremultiplied RGBA) over `dst` (unpremultiplied RGBA) using Porter-Duff `source-over`.
#[inline]
pub fn blend_rgba_pixel(dst: &mut [u8; 4], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        *dst = src;
        return;
    }
    let da = dst[3] as u32;
    let inv_sa = 255 - sa;
    let out_a = sa * 255 + da * inv_sa; // scaled by 255
    if out_a == 0 {
        *dst = [0, 0, 0, 0];
        return;
    }
    for c in 0..3 {
        let num = src[c] as u32 * sa * 255 + dst[c] as u32 * da * inv_sa;
        dst[c] = ((num + out_a / 2) / out_a).min(255) as u8;
    }
    dst[3] = ((out_a + 127) / 255).min(255) as u8;
}

/// Composite multiple `EncodeRegion`s into a single tight bounding RGBA `EncodeRegion`.
/// Returns `None` if all regions are empty/fully transparent.
pub fn composite_regions_to_rgba(
    regions: &[EncodeRegion],
    screen_width: u16,
    screen_height: u16,
) -> Option<EncodeRegion> {
    if regions.is_empty() {
        return None;
    }

    // Fast path for a single region: avoid allocating an intermediate canvas and blending over zeros.
    if regions.len() == 1 {
        let r = &regions[0];
        if r.width == 0 || r.height == 0 {
            return None;
        }
        let clipped_w = ((r.x as u32 + r.width as u32).min(screen_width as u32))
            .saturating_sub(r.x as u32) as usize;
        let clipped_h = ((r.y as u32 + r.height as u32).min(screen_height as u32))
            .saturating_sub(r.y as u32) as usize;
        if clipped_w == 0 || clipped_h == 0 {
            return None;
        }
        if clipped_w == r.width as usize && clipped_h == r.height as usize {
            let trimmed = r.trim_transparent()?;
            return Some(match trimmed.pixels {
                PixelBuffer::Rgba(_) => trimmed,
                PixelBuffer::Indexed { .. } => {
                    let rgba = trimmed.pixels.to_rgba();
                    EncodeRegion::from_rgba(trimmed.x, trimmed.y, trimmed.width, trimmed.height, rgba)
                }
            });
        }
    }

    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for r in regions {
        if r.width == 0 || r.height == 0 {
            continue;
        }
        min_x = min_x.min(r.x as u32);
        min_y = min_y.min(r.y as u32);
        max_x = max_x.max((r.x as u32 + r.width as u32).min(screen_width as u32));
        max_y = max_y.max((r.y as u32 + r.height as u32).min(screen_height as u32));
    }

    if min_x >= max_x || min_y >= max_y {
        return None;
    }

    let out_w = (max_x - min_x) as usize;
    let out_h = (max_y - min_y) as usize;
    let mut out = vec![0u8; out_w * out_h * 4];

    for r in regions {
        let rw = r.width as usize;
        let rh = r.height as usize;
        match &r.pixels {
            PixelBuffer::Rgba(src_rgba) => {
                for ry in 0..rh {
                    let sy = r.y as u32 + ry as u32;
                    if sy < min_y || sy >= max_y {
                        continue;
                    }
                    let dy = (sy - min_y) as usize;
                    for rx in 0..rw {
                        let sx = r.x as u32 + rx as u32;
                        if sx < min_x || sx >= max_x {
                            continue;
                        }
                        let dx = (sx - min_x) as usize;
                        let s_off = (ry * rw + rx) * 4;
                        let d_off = (dy * out_w + dx) * 4;
                        let src = [
                            src_rgba[s_off],
                            src_rgba[s_off + 1],
                            src_rgba[s_off + 2],
                            src_rgba[s_off + 3],
                        ];
                        if src[3] == 0 {
                            continue;
                        }
                        let mut dst = [out[d_off], out[d_off + 1], out[d_off + 2], out[d_off + 3]];
                        blend_rgba_pixel(&mut dst, src);
                        out[d_off..d_off + 4].copy_from_slice(&dst);
                    }
                }
            }
            PixelBuffer::Indexed { indices, palette } => {
                for ry in 0..rh {
                    let sy = r.y as u32 + ry as u32;
                    if sy < min_y || sy >= max_y {
                        continue;
                    }
                    let dy = (sy - min_y) as usize;
                    for rx in 0..rw {
                        let sx = r.x as u32 + rx as u32;
                        if sx < min_x || sx >= max_x {
                            continue;
                        }
                        let dx = (sx - min_x) as usize;
                        let idx = indices[ry * rw + rx] as usize;
                        let src = palette.get(idx).copied().unwrap_or([0, 0, 0, 0]);
                        if src[3] == 0 {
                            continue;
                        }
                        let d_off = (dy * out_w + dx) * 4;
                        let mut dst = [out[d_off], out[d_off + 1], out[d_off + 2], out[d_off + 3]];
                        blend_rgba_pixel(&mut dst, src);
                        out[d_off..d_off + 4].copy_from_slice(&dst);
                    }
                }
            }
        }
    }

    let merged = EncodeRegion::from_rgba(min_x as u16, min_y as u16, out_w as u16, out_h as u16, out);
    merged.trim_transparent()
}

/// Normalize a list of cues into strictly non-overlapping, time-ordered intervals,
/// borrowing non-overlapping cues without cloning their pixel buffers.
pub(crate) fn flatten_timeline_cow<'a>(
    cues: &'a [EncodeCue],
    screen_width: u16,
    screen_height: u16,
    mode: TimelineMode,
) -> Result<Vec<Cow<'a, EncodeCue>>, EncodeError> {
    if screen_width == 0 || screen_height == 0 {
        return Err(EncodeError::InvalidDimensions {
            width: screen_width,
            height: screen_height,
            reason: "canvas dimensions must be > 0".to_string(),
        });
    }

    for cue in cues {
        cue.validate(screen_width, screen_height)?;
    }

    if cues.is_empty() {
        return Ok(Vec::new());
    }

    let mut sorted_indices: Vec<usize> = (0..cues.len()).collect();
    sorted_indices.sort_by_key(|&i| (cues[i].start_ms, cues[i].end_ms, i));

    let mut has_overlap = false;
    for pair in sorted_indices.windows(2) {
        let prev = &cues[pair[0]];
        let next = &cues[pair[1]];
        if next.start_ms < prev.end_ms {
            if mode == TimelineMode::RejectOverlaps {
                return Err(EncodeError::OverlappingCues {
                    cue_index: pair[1],
                    prev_end_ms: prev.end_ms,
                    next_start_ms: next.start_ms,
                });
            }
            has_overlap = true;
            break;
        }
    }

    if !has_overlap {
        return Ok(sorted_indices
            .into_iter()
            .filter_map(|i| {
                let cue = &cues[i];
                if cue.regions.is_empty() {
                    None
                } else {
                    Some(Cow::Borrowed(cue))
                }
            })
            .collect());
    }

    Ok(
        flatten_overlapping_cues(cues, &sorted_indices, screen_width, screen_height)
            .into_iter()
            .map(Cow::Owned)
            .collect(),
    )
}

/// Owned variant of [`flatten_timeline`] that moves non-overlapping cues without cloning bitmaps.
pub(crate) fn flatten_timeline_owned(
    mut cues: Vec<EncodeCue>,
    screen_width: u16,
    screen_height: u16,
    mode: TimelineMode,
) -> Result<Vec<EncodeCue>, EncodeError> {
    if screen_width == 0 || screen_height == 0 {
        return Err(EncodeError::InvalidDimensions {
            width: screen_width,
            height: screen_height,
            reason: "canvas dimensions must be > 0".to_string(),
        });
    }

    for cue in &cues {
        cue.validate(screen_width, screen_height)?;
    }

    if cues.is_empty() {
        return Ok(Vec::new());
    }

    let mut sorted_indices: Vec<usize> = (0..cues.len()).collect();
    sorted_indices.sort_by_key(|&i| (cues[i].start_ms, cues[i].end_ms, i));

    let mut has_overlap = false;
    for pair in sorted_indices.windows(2) {
        let prev = &cues[pair[0]];
        let next = &cues[pair[1]];
        if next.start_ms < prev.end_ms {
            if mode == TimelineMode::RejectOverlaps {
                return Err(EncodeError::OverlappingCues {
                    cue_index: pair[1],
                    prev_end_ms: prev.end_ms,
                    next_start_ms: next.start_ms,
                });
            }
            has_overlap = true;
            break;
        }
    }

    if !has_overlap {
        let already_sorted = sorted_indices.iter().enumerate().all(|(pos, &idx)| pos == idx);
        if already_sorted {
            cues.retain(|c| !c.regions.is_empty());
            return Ok(cues);
        }
        let mut slots: Vec<Option<EncodeCue>> = cues.into_iter().map(Some).collect();
        return Ok(sorted_indices
            .into_iter()
            .filter_map(|i| slots[i].take().filter(|c| !c.regions.is_empty()))
            .collect());
    }

    Ok(flatten_overlapping_cues(
        &cues,
        &sorted_indices,
        screen_width,
        screen_height,
    ))
}

fn flatten_overlapping_cues(
    cues: &[EncodeCue],
    sorted_indices: &[usize],
    screen_width: u16,
    screen_height: u16,
) -> Vec<EncodeCue> {
    // Sweep-line interval partitioning across all unique boundary timestamps.
    let mut boundaries = BTreeSet::new();
    for cue in cues {
        boundaries.insert(cue.start_ms);
        boundaries.insert(cue.end_ms);
    }
    let points: Vec<u32> = boundaries.into_iter().collect();
    let mut out = Vec::new();

    for win in points.windows(2) {
        let seg_start = win[0];
        let seg_end = win[1];
        if seg_end <= seg_start {
            continue;
        }

        let active: Vec<&EncodeCue> = sorted_indices
            .iter()
            .map(|&i| &cues[i])
            .filter(|c| c.start_ms <= seg_start && c.end_ms >= seg_end && !c.regions.is_empty())
            .collect();

        if active.is_empty() {
            continue;
        }

        if active.len() == 1 {
            let c = active[0];
            let fade = if c.start_ms == seg_start && c.end_ms == seg_end {
                c.fade
            } else {
                None
            };
            out.push(EncodeCue {
                start_ms: seg_start,
                end_ms: seg_end,
                regions: c.regions.clone(),
                forced: c.forced,
                fade,
            });
            continue;
        }

        // Multiple active cues: preserve non-overlapping regions if none collide;
        // otherwise composite colliding regions into clean RGBA bitmaps.
        let mut combined_regions: Vec<EncodeRegion> = Vec::new();
        let mut forced = false;
        for c in &active {
            forced |= c.forced;
            for r in &c.regions {
                combined_regions.push(r.clone());
            }
        }

        let any_region_overlap = combined_regions
            .iter()
            .enumerate()
            .any(|(i, a)| combined_regions[i + 1..].iter().any(|b| a.overlaps(b)));

        let final_regions = if any_region_overlap {
            match composite_regions_to_rgba(&combined_regions, screen_width, screen_height) {
                Some(merged) => vec![merged],
                None => continue,
            }
        } else {
            combined_regions
        };

        out.push(EncodeCue {
            start_ms: seg_start,
            end_ms: seg_end,
            regions: final_regions,
            forced,
            fade: None,
        });
    }

    out
}

/// Normalize a list of cues into strictly non-overlapping, time-ordered intervals.
///
/// - Under `TimelineMode::RejectOverlaps`, cues are sorted by `(start_ms, end_ms)` and any
///   overlap returns `EncodeError::OverlappingCues`.
/// - Under `TimelineMode::FlattenOverlaps`, overlapping cues are sliced at every distinct
///   start/end boundary so each output interval holds all simultaneously active regions
///   (compositing overlapping regions where necessary while keeping non-overlapping regions intact).
pub fn flatten_timeline(
    cues: &[EncodeCue],
    screen_width: u16,
    screen_height: u16,
    mode: TimelineMode,
) -> Result<Vec<EncodeCue>, EncodeError> {
    Ok(
        flatten_timeline_cow(cues, screen_width, screen_height, mode)?
            .into_iter()
            .map(Cow::into_owned)
            .collect(),
    )
}

/// Extract `EncodeCue`s from a parsed `PgsParser` for cross-format transcoding.
/// Preserves pre-indexed bitmaps and palettes directly so PGS→DVB and PGS→VobSub transcoding
/// skips redundant RGBA expansion and color re-quantization.
pub fn cues_from_pgs(parser: &mut crate::PgsParser) -> (u16, u16, Vec<EncodeCue>) {
    let screen_w = parser.screen_width();
    let screen_h = parser.screen_height();
    let count = parser.count();
    let mut cues = Vec::new();

    for i in 0..count {
        let start_f = parser.get_cue_start_time(i);
        let end_f = parser.get_cue_end_time(i);
        if start_f < 0.0 || end_f <= start_f {
            continue;
        }
        let Some(regions) = parser.render_indexed_at_index(i) else {
            continue;
        };
        if regions.is_empty() {
            continue;
        }
        cues.push(EncodeCue::new(
            start_f.round() as u32,
            end_f.round() as u32,
            regions,
        ));
    }

    (screen_w, screen_h, cues)
}

/// Extract `EncodeCue`s from a loaded `VobSubParser` for cross-format transcoding.
/// Uses the lossless 4-color indexed passthrough when debanding is disabled and no `CHG_COLCON`
/// overrides are present, falling back to full RGBA rendering otherwise.
pub fn cues_from_vobsub(parser: &mut crate::VobSubParser) -> (u16, u16, Vec<EncodeCue>) {
    let screen_w = parser.screen_width();
    let screen_h = parser.screen_height();
    let count = parser.count();
    let mut cues = Vec::new();

    for i in 0..count {
        let start_f = parser.get_cue_start_time(i);
        let end_f = parser.get_cue_end_time(i);
        if start_f < 0.0 || end_f <= start_f {
            continue;
        }
        let region = if let Some(indexed) = parser.render_indexed_at_index(i) {
            indexed
        } else {
            let Some(frame) = parser.render_at_index(i) else {
                continue;
            };
            if frame.width == 0 || frame.height == 0 || frame.rgba.is_empty() {
                continue;
            }
            EncodeRegion::from_rgba(frame.x, frame.y, frame.width, frame.height, frame.rgba)
        };
        cues.push(EncodeCue::new(
            start_f.round() as u32,
            end_f.round() as u32,
            vec![region],
        ));
    }

    (screen_w, screen_h, cues)
}

/// Extract `EncodeCue`s from a parsed `DvbParser` for cross-format transcoding.
/// Preserves pre-indexed regions and CLUT palettes directly so DVB→PGS and DVB→VobSub transcoding
/// skips redundant RGBA expansion and color re-quantization.
pub fn cues_from_dvb(parser: &mut crate::DvbParser) -> (u16, u16, Vec<EncodeCue>) {
    let screen_w = parser.screen_width();
    let screen_h = parser.screen_height();
    let count = parser.count();
    let mut cues = Vec::new();

    for i in 0..count {
        let start_f = parser.get_cue_start_time(i);
        let end_f = parser.get_cue_end_time(i);
        if start_f < 0.0 || end_f <= start_f {
            continue;
        }
        let Some(regions) = parser.render_indexed_at_index(i) else {
            continue;
        };
        if regions.is_empty() {
            continue;
        }
        cues.push(EncodeCue::new(
            start_f.round() as u32,
            end_f.round() as u32,
            regions,
        ));
    }

    (screen_w, screen_h, cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_slices_overlapping_cues() {
        let r1 = EncodeRegion::from_rgba(10, 10, 2, 2, vec![255, 0, 0, 255].repeat(4));
        let r2 = EncodeRegion::from_rgba(50, 50, 2, 2, vec![0, 255, 0, 255].repeat(4));
        let cues = vec![
            EncodeCue::new(1000, 5000, vec![r1]),
            EncodeCue::new(3000, 6000, vec![r2]),
        ];

        let flat = flatten_timeline(&cues, 1920, 1080, TimelineMode::FlattenOverlaps).unwrap();
        assert_eq!(flat.len(), 3);
        assert_eq!((flat[0].start_ms, flat[0].end_ms, flat[0].regions.len()), (1000, 3000, 1));
        assert_eq!((flat[1].start_ms, flat[1].end_ms, flat[1].regions.len()), (3000, 5000, 2));
        assert_eq!((flat[2].start_ms, flat[2].end_ms, flat[2].regions.len()), (5000, 6000, 1));
    }

    #[test]
    fn reject_overlaps_errors() {
        let r = EncodeRegion::from_rgba(0, 0, 2, 2, vec![255; 16]);
        let cues = vec![
            EncodeCue::new(1000, 4000, vec![r.clone()]),
            EncodeCue::new(2000, 5000, vec![r]),
        ];
        assert!(matches!(
            flatten_timeline(&cues, 720, 480, TimelineMode::RejectOverlaps),
            Err(EncodeError::OverlappingCues { .. })
        ));
    }

    #[test]
    fn dvb_opaque_black_has_nonzero_luma() {
        let (y, _cr, _cb, t) = rgba_to_dvb_ycrcbt(0, 0, 0, 255, ColorMatrix::Bt601Limited);
        assert!(y >= 16);
        assert_eq!(t, 0);

        let (y_full, _, _, t_full) = rgba_to_dvb_ycrcbt(0, 0, 0, 255, ColorMatrix::Bt601Full);
        assert!(y_full >= 1);
        assert_eq!(t_full, 0);

        assert_eq!(rgba_to_dvb_ycrcbt(255, 255, 255, 0, ColorMatrix::Auto), (0, 0, 0, 0));
    }

    #[test]
    fn flatten_timeline_owned_and_cow_match_flatten_timeline() {
        let r1 = EncodeRegion::from_rgba(10, 10, 2, 2, [255, 0, 0, 255].repeat(4));
        let r2 = EncodeRegion::from_rgba(50, 50, 2, 2, [0, 255, 0, 255].repeat(4));
        // Unsorted non-overlapping
        let cues = vec![
            EncodeCue::new(5000, 7000, vec![r2.clone()]),
            EncodeCue::new(1000, 3000, vec![r1.clone()]),
        ];
        let expected = flatten_timeline(&cues, 1920, 1080, TimelineMode::FlattenOverlaps).unwrap();
        let owned =
            flatten_timeline_owned(cues.clone(), 1920, 1080, TimelineMode::FlattenOverlaps)
                .unwrap();
        let cow = flatten_timeline_cow(&cues, 1920, 1080, TimelineMode::FlattenOverlaps).unwrap();
        assert_eq!(owned, expected);
        assert_eq!(
            cow.into_iter().map(Cow::into_owned).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn indexed_passthrough_transcode_preserves_indexed_buffers_and_roundtrips() {
        let (w, h) = (32u16, 16u16);
        let mut rgba = vec![0u8; w as usize * h as usize * 4];
        for y in 2..14usize {
            for x in 2..30usize {
                let off = (y * w as usize + x) * 4;
                let px = if x < 16 {
                    [255, 255, 255, 255]
                } else {
                    [255, 220, 0, 255]
                };
                rgba[off..off + 4].copy_from_slice(&px);
            }
        }
        let cue = EncodeCue::new(
            1000,
            3000,
            vec![EncodeRegion::from_rgba(100, 200, w, h, rgba.clone())],
        );

        // PGS -> cues_from_pgs (must yield Indexed) -> DVB -> cues_from_dvb (must yield Indexed) -> PGS
        let sup = encode_pgs(std::slice::from_ref(&cue), PgsEncodeOptions::new(720, 480)).unwrap();
        let mut pgs_parser = crate::PgsParser::new();
        pgs_parser.parse(&sup);
        let (pw, ph, pgs_cues) = cues_from_pgs(&mut pgs_parser);
        assert_eq!((pw, ph), (720, 480));
        assert_eq!(pgs_cues.len(), 1);
        assert!(
            matches!(pgs_cues[0].regions[0].pixels, PixelBuffer::Indexed { .. }),
            "cues_from_pgs should return PixelBuffer::Indexed for lossless passthrough"
        );

        let dvb_opts = DvbEncodeOptions {
            screen_width: pw,
            screen_height: ph,
            ..Default::default()
        };
        let dvb = encode_dvb(&pgs_cues, dvb_opts).unwrap();
        let mut dvb_parser = crate::DvbParser::new();
        dvb_parser.parse(&dvb);
        let (dw, dh, dvb_cues) = cues_from_dvb(&mut dvb_parser);
        assert_eq!((dw, dh), (720, 480));
        assert_eq!(dvb_cues.len(), 1);
        assert!(
            matches!(dvb_cues[0].regions[0].pixels, PixelBuffer::Indexed { .. }),
            "cues_from_dvb should return PixelBuffer::Indexed for lossless passthrough"
        );

        let sup2 = encode_pgs(&dvb_cues, PgsEncodeOptions::new(dw, dh)).unwrap();
        let mut pgs_parser2 = crate::PgsParser::new();
        pgs_parser2.parse(&sup2);
        let idx = pgs_parser2.find_index_at_timestamp(1500.0);
        assert!(idx >= 0);
        let frame = pgs_parser2.render_at_index(idx as usize).unwrap();
        assert_eq!(frame.compositions.len(), 1);
        assert_eq!(frame.compositions[0].width, w);
        assert_eq!(frame.compositions[0].height, h);

        // VobSub (non-debanded) -> cues_from_vobsub (must yield Indexed); debanded -> RGBA fallback.
        let vob = encode_vobsub(&[cue], VobSubEncodeOptions::default()).unwrap();
        let mut vob_parser = crate::VobSubParser::new();
        vob_parser.load_from_data(&vob.idx, vob.sub);
        vob_parser.set_deband_enabled(false);
        let (_, _, vob_cues_idx) = cues_from_vobsub(&mut vob_parser);
        assert_eq!(vob_cues_idx.len(), 1);
        assert!(
            matches!(vob_cues_idx[0].regions[0].pixels, PixelBuffer::Indexed { .. }),
            "cues_from_vobsub should return PixelBuffer::Indexed when deband is off"
        );
        vob_parser.set_deband_enabled(true);
        let (_, _, vob_cues_rgba) = cues_from_vobsub(&mut vob_parser);
        assert_eq!(vob_cues_rgba.len(), 1);
        assert!(
            matches!(vob_cues_rgba[0].regions[0].pixels, PixelBuffer::Rgba(_)),
            "cues_from_vobsub should fall back to RGBA when deband is on"
        );
    }
}
