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

use std::borrow::Cow;

use crate::encode::{
    DvbEncodeOptions, EncodeCue, EncodeError, EncodedVobSub, PgsEncodeOptions, VobSubEncodeOptions,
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
    let cues = render_text_cues(
        engine,
        input,
        format,
        render_options,
        (pgs_options.screen_width, pgs_options.screen_height),
        true,
        pgs_options.frame_rate.fps(),
    )?;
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
    let cues = render_text_cues(
        engine,
        input,
        format,
        render_options,
        (vobsub_options.screen_width, vobsub_options.screen_height),
        false,
        12.0,
    )?;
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
    let cues = render_text_cues(
        engine,
        input,
        format,
        render_options,
        (vobsub_options.screen_width, vobsub_options.screen_height),
        false,
        12.0,
    )?;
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
    let cues = render_text_cues(
        engine,
        input,
        format,
        render_options,
        (dvb_options.screen_width, dvb_options.screen_height),
        false,
        12.0,
    )?;
    encode_dvb(&cues, dvb_options)
}

fn render_text_cues(
    engine: &mut TextSubtitleEngine,
    input: &str,
    format: Option<TextFormat>,
    render_options: &TextRenderOptions,
    screen_size: (u16, u16),
    allow_simple_fade: bool,
    default_fps: f32,
) -> Result<Vec<EncodeCue>, EncodeError> {
    let doc = parse_text_with_format(input, format)?;
    let mut opts = render_options.clone();
    opts.screen_width = screen_size.0;
    opts.screen_height = screen_size.1;
    opts.optimize_simple_fade &= allow_simple_fade;
    opts.animation_fps.get_or_insert(default_fps);
    engine.render_document(&doc, &opts)
}

/// Parse subtitle text using an explicit format override, or auto-detect when `format` is `None` or `Plain`.
pub fn parse_text_with_format(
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

pub(crate) fn normalize_newlines(input: &str) -> Cow<'_, str> {
    if !input.contains('\r') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

pub(crate) fn ssa_to_ass_alignment(ssa: u8) -> Option<u8> {
    match ssa {
        1 => Some(1),
        2 => Some(2),
        3 => Some(3),
        5 => Some(7),
        6 => Some(8),
        7 => Some(9),
        9 => Some(4),
        10 => Some(5),
        11 => Some(6),
        _ => None,
    }
}

pub(crate) fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

pub(crate) fn parse_fractional_ms(frac: &str) -> Option<u32> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let b = frac.as_bytes();
    let ms = match b.len() {
        1 => (b[0] - b'0') as u32 * 100,
        2 => ((b[0] - b'0') as u32 * 10 + (b[1] - b'0') as u32) * 10,
        _ => (b[0] - b'0') as u32 * 100 + (b[1] - b'0') as u32 * 10 + (b[2] - b'0') as u32,
    };
    Some(ms)
}

pub(crate) fn hms_ms_to_u32(hours: u64, minutes: u64, seconds: u64, ms: u32) -> Option<u32> {
    let total = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(ms as u64)?;
    u32::try_from(total).ok()
}

pub(crate) fn parse_hms_timestamp(
    s: &str,
    allow_comma: bool,
    require_fraction: bool,
) -> Option<u32> {
    let s = s.trim();
    let sep_pos = if allow_comma {
        s.rfind([',', '.'])
    } else {
        s.rfind('.')
    };
    let (hms, ms) = match sep_pos {
        Some(pos) => (&s[..pos], parse_fractional_ms(&s[pos + 1..])?),
        None if require_fraction => return None,
        None => (s, 0),
    };

    let mut parts = hms.split(':');
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let p3 = parts.next();
    if parts.next().is_some() {
        return None;
    }

    let (hours, minutes, seconds) = match p3 {
        Some(sec_str) => (
            parse_ascii_u64(p1)?,
            parse_ascii_u64(p2)?,
            parse_ascii_u64(sec_str)?,
        ),
        None => (0, parse_ascii_u64(p1)?, parse_ascii_u64(p2)?),
    };

    hms_ms_to_u32(hours, minutes, seconds, ms)
}

pub(crate) fn parse_hex_color(hex: &str, allow_alpha: bool) -> Option<[u8; 4]> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some([r, g, b, 255])
        }
        4 if allow_alpha => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
            Some([r, g, b, a])
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some([r, g, b, 255])
        }
        8 if allow_alpha => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some([r, g, b, a])
        }
        _ => None,
    }
}

pub(crate) fn lookup_named_color(name: &str) -> Option<[u8; 3]> {
    let lower = name.to_ascii_lowercase();
    let rgb = match lower.as_str() {
        "aliceblue" => [240, 248, 255],
        "aqua" => [0, 255, 255],
        "aquamarine" => [127, 255, 212],
        "beige" => [245, 245, 220],
        "black" => [0, 0, 0],
        "blue" => [0, 0, 255],
        "blueviolet" => [138, 43, 226],
        "brown" => [165, 42, 42],
        "chartreuse" => [127, 255, 0],
        "chocolate" => [210, 105, 30],
        "coral" => [255, 127, 80],
        "cornflowerblue" => [100, 149, 237],
        "crimson" => [220, 20, 60],
        "cyan" => [0, 255, 255],
        "darkblue" => [0, 0, 139],
        "darkcyan" => [0, 139, 139],
        "darkgray" => [169, 169, 169],
        "darkgreen" => [0, 100, 0],
        "darkgrey" => [169, 169, 169],
        "darkmagenta" => [139, 0, 139],
        "darkorange" => [255, 140, 0],
        "darkred" => [139, 0, 0],
        "darkviolet" => [148, 0, 211],
        "deeppink" => [255, 20, 147],
        "deepskyblue" => [0, 191, 255],
        "dimgray" => [105, 105, 105],
        "dimgrey" => [105, 105, 105],
        "dodgerblue" => [30, 144, 255],
        "firebrick" => [178, 34, 34],
        "forestgreen" => [34, 139, 34],
        "fuchsia" => [255, 0, 255],
        "gold" => [255, 215, 0],
        "goldenrod" => [218, 165, 32],
        "gray" => [128, 128, 128],
        "green" => [0, 128, 0],
        "greenyellow" => [173, 255, 47],
        "grey" => [128, 128, 128],
        "hotpink" => [255, 105, 180],
        "indigo" => [75, 0, 130],
        "ivory" => [255, 255, 240],
        "khaki" => [240, 230, 140],
        "lavender" => [230, 230, 250],
        "lightblue" => [173, 216, 230],
        "lightcoral" => [240, 128, 128],
        "lightcyan" => [224, 255, 255],
        "lightgray" => [211, 211, 211],
        "lightgreen" => [144, 238, 144],
        "lightgrey" => [211, 211, 211],
        "lightpink" => [255, 182, 193],
        "lightyellow" => [255, 255, 224],
        "lime" => [0, 255, 0],
        "limegreen" => [50, 205, 50],
        "magenta" => [255, 0, 255],
        "maroon" => [128, 0, 0],
        "mediumblue" => [0, 0, 205],
        "midnightblue" => [25, 25, 112],
        "navy" => [0, 0, 128],
        "olive" => [128, 128, 0],
        "orange" => [255, 165, 0],
        "orangered" => [255, 69, 0],
        "orchid" => [218, 112, 214],
        "pink" => [255, 192, 203],
        "plum" => [221, 160, 221],
        "purple" => [128, 0, 128],
        "red" => [255, 0, 0],
        "royalblue" => [65, 105, 225],
        "salmon" => [250, 128, 114],
        "seagreen" => [46, 139, 87],
        "sienna" => [160, 82, 45],
        "silver" => [192, 192, 192],
        "skyblue" => [135, 206, 235],
        "slateblue" => [106, 90, 205],
        "slategray" => [112, 128, 144],
        "slategrey" => [112, 128, 144],
        "snow" => [255, 250, 250],
        "springgreen" => [0, 255, 127],
        "steelblue" => [70, 130, 180],
        "tan" => [210, 180, 140],
        "teal" => [0, 128, 128],
        "tomato" => [255, 99, 71],
        "turquoise" => [64, 224, 208],
        "violet" => [238, 130, 238],
        "wheat" => [245, 222, 179],
        "white" => [255, 255, 255],
        "whitesmoke" => [245, 245, 245],
        "yellow" => [255, 255, 0],
        "yellowgreen" => [154, 205, 50],
        _ => return None,
    };
    Some(rgb)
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
