//! Pure-Rust text subtitle parsing (SRT, WebVTT, full ASS/SSA) and
//! font shaping / rasterization engine (`harfrust` + `swash`/`zeno` + `fontdb`).

pub mod ass;
pub mod ir;
pub mod raster;
pub mod srt;
pub mod vtt;

pub use ass::*;
pub use ir::*;
pub use raster::*;
pub use srt::*;
pub use vtt::*;

use crate::encode::{
    DvbEncodeOptions, EncodeError, EncodedVobSub, PgsEncodeOptions, VobSubEncodeOptions,
    encode_dvb, encode_pgs, encode_vobsub, encode_vobsub_mks,
};

/// Detect and parse SRT, WebVTT, or ASS/SSA automatically from raw subtitle text.
pub fn parse_text_auto(input: &str) -> Result<ParsedTextDocument, EncodeError> {
    let trimmed = input.trim_start_matches('\u{FEFF}').trim_start();
    if trimmed.starts_with("WEBVTT") {
        return parse_vtt(input);
    }
    let lower = trimmed
        .lines()
        .take(20)
        .map(|l| l.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();
    if lower.iter().any(|l| {
        l == "[script info]"
            || l == "[v4+ styles]"
            || l == "[v4 styles]"
            || l == "[events]"
            || l.starts_with("dialogue:")
    }) {
        return parse_ass(input);
    }
    parse_srt(input)
}

/// Parse SRT/WebVTT/ASS text, rasterize it with `engine`, and encode to Blu-ray PGS (`.sup`).
pub fn encode_text_to_pgs(
    engine: &mut TextSubtitleEngine,
    input: &str,
    format: Option<TextFormat>,
    render_options: &TextRenderOptions,
    pgs_options: PgsEncodeOptions,
) -> Result<Vec<u8>, EncodeError> {
    let doc = parse_text_with_format(input, format)?;
    let mut opts = render_options.clone();
    opts.screen_width = pgs_options.screen_width;
    opts.screen_height = pgs_options.screen_height;
    if opts.animation_fps.is_none() {
        opts.animation_fps = Some(pgs_options.frame_rate.fps());
    }
    let cues = engine.render_document(&doc, &opts)?;
    encode_pgs(&cues, pgs_options)
}

/// Parse SRT/WebVTT/ASS text, rasterize it with `engine`, and encode to VobSub (`.idx` + `.sub`).
pub fn encode_text_to_vobsub(
    engine: &mut TextSubtitleEngine,
    input: &str,
    format: Option<TextFormat>,
    render_options: &TextRenderOptions,
    vobsub_options: VobSubEncodeOptions,
) -> Result<EncodedVobSub, EncodeError> {
    let doc = parse_text_with_format(input, format)?;
    let mut opts = render_options.clone();
    opts.screen_width = vobsub_options.screen_width;
    opts.screen_height = vobsub_options.screen_height;
    opts.optimize_simple_fade = false;
    if opts.animation_fps.is_none() {
        opts.animation_fps = Some(12.0);
    }
    let cues = engine.render_document(&doc, &opts)?;
    encode_vobsub(&cues, vobsub_options)
}

/// Parse SRT/WebVTT/ASS text, rasterize it with `engine`, and encode to Matroska `.mks` (`S_VOBSUB`).
pub fn encode_text_to_mks(
    engine: &mut TextSubtitleEngine,
    input: &str,
    format: Option<TextFormat>,
    render_options: &TextRenderOptions,
    vobsub_options: VobSubEncodeOptions,
) -> Result<Vec<u8>, EncodeError> {
    let doc = parse_text_with_format(input, format)?;
    let mut opts = render_options.clone();
    opts.screen_width = vobsub_options.screen_width;
    opts.screen_height = vobsub_options.screen_height;
    opts.optimize_simple_fade = false;
    if opts.animation_fps.is_none() {
        opts.animation_fps = Some(12.0);
    }
    let cues = engine.render_document(&doc, &opts)?;
    encode_vobsub_mks(&cues, vobsub_options)
}

/// Parse SRT/WebVTT/ASS text, rasterize it with `engine`, and encode to DVB-SUB (ETSI EN 300 743).
pub fn encode_text_to_dvb(
    engine: &mut TextSubtitleEngine,
    input: &str,
    format: Option<TextFormat>,
    render_options: &TextRenderOptions,
    dvb_options: DvbEncodeOptions,
) -> Result<Vec<u8>, EncodeError> {
    let doc = parse_text_with_format(input, format)?;
    let mut opts = render_options.clone();
    opts.screen_width = dvb_options.screen_width;
    opts.screen_height = dvb_options.screen_height;
    opts.optimize_simple_fade = false;
    if opts.animation_fps.is_none() {
        opts.animation_fps = Some(12.0);
    }
    let cues = engine.render_document(&doc, &opts)?;
    encode_dvb(&cues, dvb_options)
}

fn parse_text_with_format(
    input: &str,
    format: Option<TextFormat>,
) -> Result<ParsedTextDocument, EncodeError> {
    match format {
        Some(TextFormat::Srt) => parse_srt(input),
        Some(TextFormat::Vtt) => parse_vtt(input),
        Some(TextFormat::Ass) => parse_ass(input),
        Some(TextFormat::Plain) | None => parse_text_auto(input),
    }
}
