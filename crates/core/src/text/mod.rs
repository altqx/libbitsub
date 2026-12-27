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
    let trimmed = input.trim_start_matches(|c: char| c == '\u{FEFF}' || c.is_whitespace());
    if has_webvtt_header(trimmed) {
        return parse_vtt(trimmed);
    }
    if split_crlf_or_cr(trimmed).take(20).any(is_ass_header_line) {
        return parse_ass(trimmed);
    }
    parse_srt(input)
}

fn has_webvtt_header(s: &str) -> bool {
    s.strip_prefix("WEBVTT").is_some_and(|rest| {
        rest.is_empty() || matches!(rest.as_bytes()[0], b' ' | b'\t' | b'\r' | b'\n')
    })
}

fn split_crlf_or_cr(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        match rest.find(['\r', '\n']) {
            Some(pos) => {
                let line = &rest[..pos];
                let after = &rest[pos + 1..];
                rest = if rest.as_bytes()[pos] == b'\r' && after.starts_with('\n') {
                    &after[1..]
                } else {
                    after
                };
                Some(line)
            }
            None => {
                let line = rest;
                rest = "";
                Some(line)
            }
        }
    })
}

fn is_ass_header_line(line: &str) -> bool {
    let l = line.trim();
    l.eq_ignore_ascii_case("[script info]")
        || l.eq_ignore_ascii_case("[v4+ styles]")
        || l.eq_ignore_ascii_case("[v4 styles]")
        || l.eq_ignore_ascii_case("[events]")
        || l.as_bytes()
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"dialogue:"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_text_auto_handles_leading_whitespace_vtt_non_header_prefix_and_cr_only_ass() {
        let leading_ws_vtt =
            "\n  \u{FEFF}\u{FEFF}WEBVTT - Intro\n\n00:00:01.000 --> 00:00:02.000\nHello VTT\n";
        let vtt_doc = parse_text_auto(leading_ws_vtt).unwrap();
        assert_eq!(vtt_doc.format, TextFormat::Vtt);
        assert_eq!(vtt_doc.events.len(), 1);
        assert_eq!(
            vtt_doc.events[0].spans[0].content,
            SpanContent::Text("Hello VTT".into())
        );

        let webvtt_prefix_srt = "WEBVTT_notes\n1\n00:00:01,000 --> 00:00:02,000\nHello SRT\n";
        let srt_doc = parse_text_auto(webvtt_prefix_srt).unwrap();
        assert_eq!(srt_doc.format, TextFormat::Srt);
        assert_eq!(srt_doc.events.len(), 1);
        assert_eq!(
            srt_doc.events[0].spans[0].content,
            SpanContent::Text("Hello SRT".into())
        );

        let cr_only_ass = "[Script Info]\rPlayResX: 1920\r[Events]\rDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello ASS\r";
        let ass_doc = parse_text_auto(cr_only_ass).unwrap();
        assert_eq!(ass_doc.format, TextFormat::Ass);
        assert_eq!(ass_doc.events.len(), 1);
        assert_eq!(
            ass_doc.events[0].spans[0].content,
            SpanContent::Text("Hello ASS".into())
        );
    }
}
