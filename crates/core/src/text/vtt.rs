//! Zero-dependency WebVTT (`.vtt`) parser.
//!
//! Implements W3C WebVTT core syntax and fail-open cue parsing:
//! - Validates `WEBVTT` file header (after optional UTF-8 BOM).
//! - Skips `NOTE` blocks, parses `REGION` blocks, and parses `STYLE` blocks
//!   (`::cue` and `::cue(.class)` color/font-weight/font-style/font-family rules).
//! - Parses `[HH:]MM:SS.mmm --> [HH:]MM:SS.mmm` timing lines and cue settings
//!   (`align`, `line`, `position`, `size`, `region`, `vertical`).
//! - Parses cue payload markup: `<b>`, `<i>`, `<u>`, `<c.class1.class2>` (including
//!   W3C default color classes `.white`, `.lime`, `.cyan`, `.red`, `.yellow`,
//!   `.magenta`, `.blue`, `.black`, and `.bg_*`), `<v Speaker>`, `<lang ...>`,
//!   `<ruby>`/`<rt>` graceful text fallback, intra-cue timestamp tags
//!   `<[HH:]MM:SS.mmm>` (populating `StyledSpan.reveal_offset_ms`), and character
//!   references (`&amp;`, `&lt;`, `&gt;`, `&lrm;`, `&rlm;`, `&nbsp;`).

use std::borrow::Cow;
use std::collections::HashMap;

use crate::encode::EncodeError;
use crate::text::ir::{
    AssColor, EventEffect, OverrideOp, ParsedTextDocument, ScriptInfo, SpanContent, StyledSpan,
    TextFormat, TextStyle, TimedTextEvent, VttBoxLayout,
};

/// Parse a WebVTT (`.vtt`) document into the shared text IR.
pub fn parse_vtt(input: &str) -> Result<ParsedTextDocument, EncodeError> {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = normalize_newlines(stripped);
    let lines: Vec<&str> = normalized.split('\n').collect();

    let first_line = lines.first().copied().unwrap_or("");
    if !is_valid_webvtt_header(first_line) {
        return Err(EncodeError::TextError(
            "invalid WebVTT file: missing WEBVTT header".to_string(),
        ));
    }

    let mut i = 1;
    while i < lines.len() && !lines[i].trim().is_empty() {
        i += 1;
    }

    let mut default_style = TextStyle::default();
    let mut class_styles: HashMap<String, CssStyleProps> = HashMap::new();
    let mut regions: HashMap<String, VttRegion> = HashMap::new();
    let mut events = Vec::new();

    while i < lines.len() {
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        if i >= lines.len() {
            break;
        }

        let block_start = i;
        while i < lines.len() && !lines[i].trim().is_empty() {
            i += 1;
        }
        let block = &lines[block_start..i];
        if block.is_empty() {
            continue;
        }

        let head = block[0].trim();

        if head == "NOTE" || head.starts_with("NOTE ") || head.starts_with("NOTE\t") {
            continue;
        }

        if head == "STYLE" || head.starts_with("STYLE ") || head.starts_with("STYLE\t") {
            let css_body = block[1..].join("\n");
            parse_vtt_style_block(&css_body, &mut default_style, &mut class_styles);
            continue;
        }

        if head == "REGION" || head.starts_with("REGION ") || head.starts_with("REGION\t") {
            if let Some(region) = parse_vtt_region_block(&block[1..]) {
                regions.insert(region.id.clone(), region);
            }
            continue;
        }

        let (timing_line, payload_lines) = if block[0].contains("-->") {
            (block[0], &block[1..])
        } else if block.len() >= 2 && block[1].contains("-->") {
            (block[1], &block[2..])
        } else {
            continue;
        };

        let Some(parsed_timing) = parse_vtt_timing_line(timing_line, &regions) else {
            continue;
        };
        if parsed_timing.end_ms < parsed_timing.start_ms || payload_lines.is_empty() {
            continue;
        }

        let spans = parse_vtt_payload(payload_lines, parsed_timing.start_ms, &class_styles);
        if spans.is_empty() {
            continue;
        }

        events.push(TimedTextEvent {
            layer: 0,
            start_ms: parsed_timing.start_ms,
            end_ms: parsed_timing.end_ms,
            style_name: "Default".to_string(),
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
            effect: EventEffect::None,
            alignment_override: parsed_timing.alignment_override,
            pos: None,
            move_effect: None,
            origin: None,
            fade: None,
            clip: None,
            wrap_style_override: None,
            spans,
            forced: false,
            vtt_box: parsed_timing.vtt_box,
        });
    }

    Ok(ParsedTextDocument {
        format: TextFormat::Vtt,
        script_info: ScriptInfo::default(),
        styles: vec![default_style],
        events,
        embedded_fonts: Vec::new(),
    })
}

fn is_valid_webvtt_header(line: &str) -> bool {
    if let Some(rest) = line.strip_prefix("WEBVTT") {
        rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')
    } else {
        false
    }
}

fn normalize_newlines(input: &str) -> Cow<'_, str> {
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

#[derive(Debug, Clone, Default)]
struct VttRegion {
    id: String,
    width_fraction: Option<f32>,
    viewport_x: Option<f32>,
    viewport_y: Option<f32>,
}

fn parse_vtt_region_block(lines: &[&str]) -> Option<VttRegion> {
    let mut region = VttRegion::default();
    for &line in lines {
        for token in line.split_whitespace() {
            let Some((k, v)) = token.split_once(':') else {
                continue;
            };
            match k {
                "id" => region.id = v.to_string(),
                "width" => {
                    if let Some(f) = parse_percent_fraction(v) {
                        region.width_fraction = Some(f);
                    }
                }
                "viewportanchor" => {
                    if let Some((x_str, y_str)) = v.split_once(',') {
                        region.viewport_x = parse_percent_fraction(x_str);
                        region.viewport_y = parse_percent_fraction(y_str);
                    }
                }
                _ => {}
            }
        }
    }
    if region.id.is_empty() {
        None
    } else {
        Some(region)
    }
}

#[derive(Debug, Clone, Default)]
struct CssStyleProps {
    color: Option<AssColor>,
    background: Option<AssColor>,
    font_weight: Option<u16>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikeout: Option<bool>,
    font_family: Option<String>,
    font_size: Option<f32>,
}

impl CssStyleProps {
    fn merge_from(&mut self, other: &CssStyleProps) {
        if other.color.is_some() {
            self.color = other.color;
        }
        if other.background.is_some() {
            self.background = other.background;
        }
        if other.font_weight.is_some() {
            self.font_weight = other.font_weight;
        }
        if other.italic.is_some() {
            self.italic = other.italic;
        }
        if other.underline.is_some() {
            self.underline = other.underline;
        }
        if other.strikeout.is_some() {
            self.strikeout = other.strikeout;
        }
        if other.font_family.is_some() {
            self.font_family = other.font_family.clone();
        }
        if other.font_size.is_some() {
            self.font_size = other.font_size;
        }
    }

    fn apply_to_text_style(&self, style: &mut TextStyle) {
        if let Some(c) = self.color {
            style.primary_color = c;
        }
        if let Some(bg) = self.background {
            style.back_color = bg;
        }
        if let Some(w) = self.font_weight {
            style.bold = w;
        }
        if let Some(it) = self.italic {
            style.italic = it;
        }
        if let Some(u) = self.underline {
            style.underline = u;
        }
        if let Some(s) = self.strikeout {
            style.strikeout = s;
        }
        if let Some(ref f) = self.font_family {
            style.font_name = f.clone();
        }
        if let Some(sz) = self.font_size {
            style.font_size = sz;
        }
    }
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("*/") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn parse_vtt_style_block(
    css: &str,
    default_style: &mut TextStyle,
    class_styles: &mut HashMap<String, CssStyleProps>,
) {
    let clean = strip_css_comments(css);
    let mut rest = clean.as_str();

    while let Some(open) = rest.find('{') {
        let selectors_str = rest[..open].trim();
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            break;
        };
        let decls_str = &after_open[..close];
        rest = &after_open[close + 1..];

        let props = parse_css_declarations(decls_str);

        for selector in selectors_str.split(',') {
            let sel = selector.trim();
            if sel.eq_ignore_ascii_case("::cue") {
                props.apply_to_text_style(default_style);
            } else if let Some(inner) = strip_cue_pseudo_args(sel) {
                let inner = inner.trim();
                let class_part = inner.strip_prefix("c.").or_else(|| inner.strip_prefix('.'));
                if let Some(cls) = class_part {
                    for single in cls.split('.') {
                        let single = single.trim();
                        if !single.is_empty() {
                            class_styles
                                .entry(single.to_string())
                                .or_default()
                                .merge_from(&props);
                        }
                    }
                }
            }
        }
    }
}

fn strip_cue_pseudo_args(sel: &str) -> Option<&str> {
    let lower_prefix = sel.get(..6)?;
    if !lower_prefix.eq_ignore_ascii_case("::cue(") {
        return None;
    }
    let rest = &sel[6..];
    rest.strip_suffix(')')
}

fn parse_css_declarations(decls: &str) -> CssStyleProps {
    let mut props = CssStyleProps::default();
    for decl in decls.split(';') {
        let Some((key, val)) = decl.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_end_matches("!important").trim();
        if key.is_empty() || val.is_empty() {
            continue;
        }

        if key.eq_ignore_ascii_case("color") {
            if let Some(c) = parse_css_color(val) {
                props.color = Some(c);
            }
        } else if key.eq_ignore_ascii_case("background-color")
            || key.eq_ignore_ascii_case("background")
        {
            if let Some(c) = parse_css_color(val) {
                props.background = Some(c);
            }
        } else if key.eq_ignore_ascii_case("font-weight") {
            if val.eq_ignore_ascii_case("bold") || val.eq_ignore_ascii_case("bolder") {
                props.font_weight = Some(700);
            } else if val.eq_ignore_ascii_case("normal") || val.eq_ignore_ascii_case("lighter") {
                props.font_weight = Some(400);
            } else if let Ok(w) = val.parse::<u16>() {
                if (100..=900).contains(&w) {
                    props.font_weight = Some(w);
                }
            }
        } else if key.eq_ignore_ascii_case("font-style") {
            if val.eq_ignore_ascii_case("italic") || val.eq_ignore_ascii_case("oblique") {
                props.italic = Some(true);
            } else if val.eq_ignore_ascii_case("normal") {
                props.italic = Some(false);
            }
        } else if key.eq_ignore_ascii_case("text-decoration") {
            let lower = val.to_ascii_lowercase();
            if lower.contains("underline") {
                props.underline = Some(true);
            }
            if lower.contains("line-through") {
                props.strikeout = Some(true);
            }
            if lower == "none" {
                props.underline = Some(false);
                props.strikeout = Some(false);
            }
        } else if key.eq_ignore_ascii_case("font-family") {
            if let Some(first) = val.split(',').next() {
                let family = first.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !family.is_empty() {
                    props.font_family = Some(family.to_string());
                }
            }
        } else if key.eq_ignore_ascii_case("font-size") {
            if let Some(px) = val.strip_suffix("px").or_else(|| val.strip_suffix("PX")) {
                if let Ok(sz) = px.trim().parse::<f32>() {
                    if sz.is_finite() && sz > 0.0 {
                        props.font_size = Some(sz);
                    }
                }
            }
        }
    }
    props
}

#[derive(Clone, Copy)]
enum HorizontalAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy)]
enum VerticalBand {
    Bottom,
    Middle,
    Top,
}

impl VerticalBand {
    fn from_line_fraction(line_fraction: Option<f32>) -> Self {
        match line_fraction {
            Some(lf) if lf < 0.33 => Self::Top,
            Some(lf) if lf <= 0.67 => Self::Middle,
            _ => Self::Bottom,
        }
    }

    fn ass_numpad_alignment(self, horizontal: HorizontalAlign) -> u8 {
        match (self, horizontal) {
            (Self::Bottom, HorizontalAlign::Left) => 1,
            (Self::Bottom, HorizontalAlign::Center) => 2,
            (Self::Bottom, HorizontalAlign::Right) => 3,
            (Self::Middle, HorizontalAlign::Left) => 4,
            (Self::Middle, HorizontalAlign::Center) => 5,
            (Self::Middle, HorizontalAlign::Right) => 6,
            (Self::Top, HorizontalAlign::Left) => 7,
            (Self::Top, HorizontalAlign::Center) => 8,
            (Self::Top, HorizontalAlign::Right) => 9,
        }
    }
}

struct ParsedVttTiming {
    start_ms: u32,
    end_ms: u32,
    alignment_override: Option<u8>,
    vtt_box: Option<VttBoxLayout>,
}

fn parse_vtt_timing_line(
    line: &str,
    regions: &HashMap<String, VttRegion>,
) -> Option<ParsedVttTiming> {
    let arrow = line.find("-->")?;
    let left = line[..arrow].trim();
    let right_full = line[arrow + 3..].trim();
    if left.is_empty() || right_full.is_empty() {
        return None;
    }

    let mut right_tokens = right_full.split_whitespace();
    let end_token = right_tokens.next()?;
    let start_ms = parse_vtt_timestamp(left)?;
    let end_ms = parse_vtt_timestamp(end_token)?;

    let mut align: Option<HorizontalAlign> = None;
    let mut size_fraction: Option<f32> = None;
    let mut position_fraction: Option<f32> = None;
    let mut line_fraction: Option<f32> = None;
    let mut region_id: Option<&str> = None;

    for token in right_tokens {
        let Some((k, v)) = token.split_once(':') else {
            continue;
        };
        match k {
            "align" => {
                align = match v {
                    "start" | "left" => Some(HorizontalAlign::Left),
                    "center" | "middle" => Some(HorizontalAlign::Center),
                    "end" | "right" => Some(HorizontalAlign::Right),
                    _ => align,
                };
            }
            "size" => {
                if let Some(f) = parse_percent_fraction(v) {
                    size_fraction = Some(f);
                }
            }
            "position" => {
                let pos_part = v.split(',').next().unwrap_or(v);
                if let Some(f) = parse_percent_fraction(pos_part) {
                    position_fraction = Some(f);
                }
            }
            "line" => {
                let line_part = v.split(',').next().unwrap_or(v);
                if line_part != "auto" {
                    if let Some(f) = parse_percent_fraction(line_part) {
                        line_fraction = Some(f);
                    } else if let Ok(n) = line_part.parse::<i32>() {
                        // Snap-to-lines: 0 = top, positive counts down from top,
                        // -1 = bottom, negative counts up from bottom (~20 lines/screen).
                        let frac = if n >= 0 {
                            (n as f32 * 0.05).clamp(0.0, 1.0)
                        } else {
                            (1.0 + (n + 1) as f32 * 0.05).clamp(0.0, 1.0)
                        };
                        line_fraction = Some(frac);
                    }
                }
            }
            "region" => {
                region_id = Some(v);
            }
            _ => {}
        }
    }

    if let Some(rid) = region_id {
        if let Some(reg) = regions.get(rid) {
            if size_fraction.is_none() {
                size_fraction = reg.width_fraction;
            }
            if position_fraction.is_none() {
                position_fraction = reg.viewport_x;
            }
            if line_fraction.is_none() {
                line_fraction = reg.viewport_y;
            }
        }
    }

    let has_box = size_fraction.is_some() || position_fraction.is_some() || line_fraction.is_some();

    let vtt_box = if has_box {
        Some(VttBoxLayout {
            size_fraction: size_fraction.unwrap_or(1.0),
            position_fraction,
            line_fraction,
        })
    } else {
        None
    };

    let alignment_override = if align.is_some() || line_fraction.is_some() {
        let horizontal = align.unwrap_or(HorizontalAlign::Center);
        let vertical = VerticalBand::from_line_fraction(line_fraction);
        Some(vertical.ass_numpad_alignment(horizontal))
    } else {
        None
    };

    Some(ParsedVttTiming {
        start_ms,
        end_ms,
        alignment_override,
        vtt_box,
    })
}

fn parse_percent_fraction(s: &str) -> Option<f32> {
    let num = s.trim().strip_suffix('%')?;
    let pct: f32 = num.trim().parse().ok()?;
    if pct.is_finite() {
        Some((pct / 100.0).clamp(0.0, 1.0))
    } else {
        None
    }
}

fn parse_vtt_timestamp(s: &str) -> Option<u32> {
    let s = s.trim();
    let dot_pos = s.rfind('.')?;
    let frac = &s[dot_pos + 1..];
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match frac.len() {
        1 => (frac.as_bytes()[0] - b'0') as u32 * 100,
        2 => ((frac.as_bytes()[0] - b'0') as u32 * 10 + (frac.as_bytes()[1] - b'0') as u32) * 10,
        _ => {
            (frac.as_bytes()[0] - b'0') as u32 * 100
                + (frac.as_bytes()[1] - b'0') as u32 * 10
                + (frac.as_bytes()[2] - b'0') as u32
        }
    };

    let hms = &s[..dot_pos];
    let mut parts = hms.split(':');
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let p3 = parts.next();
    if parts.next().is_some() {
        return None;
    }

    let (hours, minutes, seconds): (u64, u64, u64) = match p3 {
        Some(sec_str) => (
            parse_ascii_u64(p1)?,
            parse_ascii_u64(p2)?,
            parse_ascii_u64(sec_str)?,
        ),
        None => (0, parse_ascii_u64(p1)?, parse_ascii_u64(p2)?),
    };

    let total = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(ms as u64)?;
    u32::try_from(total).ok()
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[derive(Debug, Clone)]
enum VttTagFrame {
    Bold,
    Italic,
    Underline,
    Classes { tag: String, props: CssStyleProps },
    Passthrough { tag: String },
}

fn parse_vtt_payload(
    lines: &[&str],
    cue_start_ms: u32,
    class_styles: &HashMap<String, CssStyleProps>,
) -> Vec<StyledSpan> {
    let mut stack: Vec<VttTagFrame> = Vec::new();
    let mut spans = Vec::new();
    let mut reveal_offset_ms: Option<u32> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if line_idx > 0 {
            spans.push(StyledSpan {
                content: SpanContent::HardBreak,
                overrides: Vec::new(),
                transforms: Vec::new(),
                karaoke: None,
                reveal_offset_ms,
            });
        }

        let mut text_buf = String::new();
        let bytes = line.as_bytes();
        let mut pos = 0;
        let mut next_gt: Option<usize> = None;
        let mut no_more_gt = false;

        while pos < bytes.len() {
            match bytes[pos] {
                b'<' => {
                    if !no_more_gt {
                        let close_abs = match next_gt {
                            Some(idx) if idx > pos => Some(idx),
                            _ => {
                                let found = line[pos + 1..].find('>').map(|rel| pos + 1 + rel);
                                next_gt = found;
                                if found.is_none() {
                                    no_more_gt = true;
                                }
                                found
                            }
                        };
                        if let Some(close_abs) = close_abs {
                            let inner = &line[pos + 1..close_abs];
                            let next_pos = close_abs + 1;

                            if !inner.contains('<') {
                                if inner.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
                                    if let Some(ts_ms) = parse_vtt_timestamp(inner) {
                                        flush_vtt_text(
                                            &mut text_buf,
                                            &stack,
                                            reveal_offset_ms,
                                            &mut spans,
                                        );
                                        reveal_offset_ms = Some(ts_ms.saturating_sub(cue_start_ms));
                                        pos = next_pos;
                                        continue;
                                    }
                                }

                                if let Some(tag_action) = parse_vtt_tag(inner, class_styles) {
                                    flush_vtt_text(
                                        &mut text_buf,
                                        &stack,
                                        reveal_offset_ms,
                                        &mut spans,
                                    );
                                    match tag_action {
                                        VttTagAction::Open(frame) => stack.push(frame),
                                        VttTagAction::Close(tag_name) => {
                                            pop_vtt_tag(&mut stack, &tag_name)
                                        }
                                    }
                                    pos = next_pos;
                                    continue;
                                }
                            }
                        }
                    }
                    text_buf.push('<');
                    pos += 1;
                }
                b'&' => {
                    if let Some((entity_len, decoded)) = decode_vtt_entity(&line[pos..]) {
                        text_buf.push(decoded);
                        pos += entity_len;
                    } else {
                        text_buf.push('&');
                        pos += 1;
                    }
                }
                _ => {
                    let ch = line[pos..].chars().next().unwrap();
                    text_buf.push(ch);
                    pos += ch.len_utf8();
                }
            }
        }

        flush_vtt_text(&mut text_buf, &stack, reveal_offset_ms, &mut spans);
    }

    spans
}

fn flush_vtt_text(
    buf: &mut String,
    stack: &[VttTagFrame],
    reveal_offset_ms: Option<u32>,
    spans: &mut Vec<StyledSpan>,
) {
    if buf.is_empty() {
        return;
    }
    let text = std::mem::take(buf);
    let overrides = compute_vtt_overrides(stack);
    spans.push(StyledSpan {
        content: SpanContent::Text(text),
        overrides,
        transforms: Vec::new(),
        karaoke: None,
        reveal_offset_ms,
    });
}

fn compute_vtt_overrides(stack: &[VttTagFrame]) -> Vec<OverrideOp> {
    let mut bold: Option<u16> = None;
    let mut italic: Option<bool> = None;
    let mut underline: Option<bool> = None;
    let mut strikeout: Option<bool> = None;
    let mut color: Option<AssColor> = None;
    let mut background: Option<AssColor> = None;
    let mut font_family: Option<String> = None;
    let mut font_size: Option<f32> = None;

    for frame in stack {
        match frame {
            VttTagFrame::Bold => bold = Some(700),
            VttTagFrame::Italic => italic = Some(true),
            VttTagFrame::Underline => underline = Some(true),
            VttTagFrame::Classes { props, .. } => {
                if let Some(c) = props.color {
                    color = Some(c);
                }
                if let Some(bg) = props.background {
                    background = Some(bg);
                }
                if let Some(w) = props.font_weight {
                    bold = Some(w);
                }
                if let Some(it) = props.italic {
                    italic = Some(it);
                }
                if let Some(u) = props.underline {
                    underline = Some(u);
                }
                if let Some(s) = props.strikeout {
                    strikeout = Some(s);
                }
                if let Some(ref f) = props.font_family {
                    font_family = Some(f.clone());
                }
                if let Some(sz) = props.font_size {
                    font_size = Some(sz);
                }
            }
            VttTagFrame::Passthrough { .. } => {}
        }
    }

    let mut ops = Vec::new();
    if let Some(w) = bold {
        ops.push(OverrideOp::Bold(w));
    }
    if let Some(it) = italic {
        ops.push(OverrideOp::Italic(it));
    }
    if let Some(u) = underline {
        ops.push(OverrideOp::Underline(u));
    }
    if let Some(s) = strikeout {
        ops.push(OverrideOp::StrikeOut(s));
    }
    if let Some(c) = color {
        ops.push(OverrideOp::PrimaryColor([c.r, c.g, c.b]));
        if c.a != 255 {
            ops.push(OverrideOp::PrimaryAlpha(c.a));
        }
    }
    if let Some(bg) = background {
        ops.push(OverrideOp::BackColor([bg.r, bg.g, bg.b]));
        ops.push(OverrideOp::BackAlpha(bg.a));
    }
    if let Some(f) = font_family {
        ops.push(OverrideOp::FontName(f));
    }
    if let Some(sz) = font_size {
        ops.push(OverrideOp::FontSize(sz));
    }
    ops
}

enum VttTagAction {
    Open(VttTagFrame),
    Close(String),
}

fn parse_vtt_tag(
    inner: &str,
    class_styles: &HashMap<String, CssStyleProps>,
) -> Option<VttTagAction> {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(close_name) = trimmed.strip_prefix('/') {
        let name = close_name.trim().to_ascii_lowercase();
        return match name.as_str() {
            "b" | "i" | "u" | "c" | "v" | "lang" | "ruby" | "rt" => Some(VttTagAction::Close(name)),
            _ => None,
        };
    }

    let head = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let mut dot_parts = head.split('.');
    let tag_name = dot_parts.next()?.to_ascii_lowercase();
    let classes: Vec<&str> = dot_parts.filter(|s| !s.is_empty()).collect();

    match tag_name.as_str() {
        "b" if classes.is_empty() => Some(VttTagAction::Open(VttTagFrame::Bold)),
        "i" if classes.is_empty() => Some(VttTagAction::Open(VttTagFrame::Italic)),
        "u" if classes.is_empty() => Some(VttTagAction::Open(VttTagFrame::Underline)),
        "b" | "i" | "u" | "c" | "v" | "lang" => {
            let mut props = resolve_vtt_classes(&classes, class_styles);
            if tag_name == "b" && props.font_weight.is_none() {
                props.font_weight = Some(700);
            } else if tag_name == "i" && props.italic.is_none() {
                props.italic = Some(true);
            } else if tag_name == "u" && props.underline.is_none() {
                props.underline = Some(true);
            }
            Some(VttTagAction::Open(VttTagFrame::Classes {
                tag: tag_name,
                props,
            }))
        }
        "ruby" | "rt" => Some(VttTagAction::Open(VttTagFrame::Passthrough {
            tag: tag_name,
        })),
        _ => None,
    }
}

fn pop_vtt_tag(stack: &mut Vec<VttTagFrame>, closing_tag: &str) {
    if let Some(pos) = stack.iter().rposition(|f| match f {
        VttTagFrame::Bold => closing_tag == "b",
        VttTagFrame::Italic => closing_tag == "i",
        VttTagFrame::Underline => closing_tag == "u",
        VttTagFrame::Classes { tag, .. } => tag == closing_tag,
        VttTagFrame::Passthrough { tag } => tag == closing_tag,
    }) {
        stack.remove(pos);
    }
}

fn resolve_vtt_classes(
    classes: &[&str],
    class_styles: &HashMap<String, CssStyleProps>,
) -> CssStyleProps {
    let mut props = CssStyleProps::default();
    for &cls in classes {
        // W3C WebVTT §5 default foreground and background color classes.
        match cls {
            "white" => props.color = Some(AssColor::rgba(255, 255, 255, 255)),
            "lime" => props.color = Some(AssColor::rgba(0, 255, 0, 255)),
            "cyan" => props.color = Some(AssColor::rgba(0, 255, 255, 255)),
            "red" => props.color = Some(AssColor::rgba(255, 0, 0, 255)),
            "yellow" => props.color = Some(AssColor::rgba(255, 255, 0, 255)),
            "magenta" => props.color = Some(AssColor::rgba(255, 0, 255, 255)),
            "blue" => props.color = Some(AssColor::rgba(0, 0, 255, 255)),
            "black" => props.color = Some(AssColor::rgba(0, 0, 0, 255)),
            "bg_white" => props.background = Some(AssColor::rgba(255, 255, 255, 255)),
            "bg_lime" => props.background = Some(AssColor::rgba(0, 255, 0, 255)),
            "bg_cyan" => props.background = Some(AssColor::rgba(0, 255, 255, 255)),
            "bg_red" => props.background = Some(AssColor::rgba(255, 0, 0, 255)),
            "bg_yellow" => props.background = Some(AssColor::rgba(255, 255, 0, 255)),
            "bg_magenta" => props.background = Some(AssColor::rgba(255, 0, 255, 255)),
            "bg_blue" => props.background = Some(AssColor::rgba(0, 0, 255, 255)),
            "bg_black" => props.background = Some(AssColor::rgba(0, 0, 0, 255)),
            _ => {}
        }
        if let Some(custom) = class_styles.get(cls) {
            props.merge_from(custom);
        }
    }
    props
}

fn decode_vtt_entity(s: &str) -> Option<(usize, char)> {
    let bytes = s.as_bytes();
    let max_end = bytes.len().min(13);
    let semi = bytes[..max_end].iter().position(|&b| b == b';')?;
    let name = &s[1..semi];
    let ch = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "lrm" => '\u{200E}',
        "rlm" => '\u{200F}',
        "nbsp" => '\u{00A0}',
        "quot" => '"',
        "apos" => '\'',
        _ if name.starts_with("#x") || name.starts_with("#X") => {
            let cp = u32::from_str_radix(&name[2..], 16).ok()?;
            char::from_u32(cp)?
        }
        _ if name.starts_with('#') => {
            let cp = name[1..].parse::<u32>().ok()?;
            char::from_u32(cp)?
        }
        _ => return None,
    };
    Some((semi + 1, ch))
}

fn parse_css_color(raw: &str) -> Option<AssColor> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(AssColor::rgba(r, g, b, 255))
            }
            4 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
                Some(AssColor::rgba(r, g, b, a))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(AssColor::rgba(r, g, b, 255))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some(AssColor::rgba(r, g, b, a))
            }
            _ => None,
        };
    }

    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
        if parts.len() == 4 {
            let r: u8 = parts[0].parse().ok()?;
            let g: u8 = parts[1].parse().ok()?;
            let b: u8 = parts[2].parse().ok()?;
            let af: f32 = parts[3].parse().ok()?;
            if !af.is_finite() {
                return None;
            }
            let a = (af.clamp(0.0, 1.0) * 255.0).round() as u8;
            return Some(AssColor::rgba(r, g, b, a));
        }
    }
    if let Some(inner) = lower.strip_prefix("rgb(").and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
        if parts.len() == 3 {
            let r: u8 = parts[0].parse().ok()?;
            let g: u8 = parts[1].parse().ok()?;
            let b: u8 = parts[2].parse().ok()?;
            return Some(AssColor::rgba(r, g, b, 255));
        }
    }

    if lower == "transparent" {
        return Some(AssColor::TRANSPARENT);
    }

    const NAMED: &[(&str, [u8; 3])] = &[
        ("aqua", [0, 255, 255]),
        ("black", [0, 0, 0]),
        ("blue", [0, 0, 255]),
        ("coral", [255, 127, 80]),
        ("crimson", [220, 20, 60]),
        ("cyan", [0, 255, 255]),
        ("darkblue", [0, 0, 139]),
        ("darkgray", [169, 169, 169]),
        ("darkgreen", [0, 100, 0]),
        ("darkred", [139, 0, 0]),
        ("fuchsia", [255, 0, 255]),
        ("gold", [255, 215, 0]),
        ("gray", [128, 128, 128]),
        ("green", [0, 128, 0]),
        ("grey", [128, 128, 128]),
        ("indigo", [75, 0, 130]),
        ("lightblue", [173, 216, 230]),
        ("lightgray", [211, 211, 211]),
        ("lightgreen", [144, 238, 144]),
        ("lime", [0, 255, 0]),
        ("magenta", [255, 0, 255]),
        ("maroon", [128, 0, 0]),
        ("navy", [0, 0, 128]),
        ("olive", [128, 128, 0]),
        ("orange", [255, 165, 0]),
        ("pink", [255, 192, 203]),
        ("purple", [128, 0, 128]),
        ("red", [255, 0, 0]),
        ("silver", [192, 192, 192]),
        ("skyblue", [135, 206, 235]),
        ("teal", [0, 128, 128]),
        ("tomato", [255, 99, 71]),
        ("violet", [238, 130, 238]),
        ("white", [255, 255, 255]),
        ("yellow", [255, 255, 0]),
    ];

    NAMED
        .binary_search_by_key(&lower.as_str(), |&(k, _)| k)
        .ok()
        .map(|idx| {
            let [r, g, b] = NAMED[idx].1;
            AssColor::rgba(r, g, b, 255)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_webvtt_header() {
        assert!(parse_vtt("00:01.000 --> 00:02.000\nHello").is_err());
        assert!(parse_vtt("WEBVTTX\n\n00:01.000 --> 00:02.000\nHello").is_err());
    }

    #[test]
    fn parses_header_bom_notes_regions_and_short_timestamps() {
        let vtt = "\u{FEFF}WEBVTT - Sample Track\r\nKind: captions\r\n\r\nNOTE\r\nThis comment should be skipped.\r\n\r\nREGION\r\nid:topbox width:50% viewportanchor:25%,10%\r\n\r\ncue-1\r\n00:01.250 --> 00:03.500 region:topbox\r\nHello\r\nWorld\r\n";
        let doc = parse_vtt(vtt).unwrap();
        assert_eq!(doc.format, TextFormat::Vtt);
        assert_eq!(doc.events.len(), 1);

        let ev = &doc.events[0];
        assert_eq!(ev.start_ms, 1250);
        assert_eq!(ev.end_ms, 3500);
        assert_eq!(ev.alignment_override, Some(8));
        assert_eq!(
            ev.vtt_box,
            Some(VttBoxLayout {
                size_fraction: 0.5,
                position_fraction: Some(0.25),
                line_fraction: Some(0.10),
            })
        );
        assert_eq!(ev.spans.len(), 3);
        assert_eq!(ev.spans[0].content, SpanContent::Text("Hello".into()));
        assert_eq!(ev.spans[1].content, SpanContent::HardBreak);
        assert_eq!(ev.spans[2].content, SpanContent::Text("World".into()));
    }

    #[test]
    fn parses_style_blocks_and_default_color_classes() {
        let vtt = "\
WEBVTT

STYLE
/* base style */
::cue {
  color: #ffee00;
  font-family: \"Inter\", sans-serif;
}
::cue(.shout) {
  color: rgb(255, 64, 32);
  font-weight: bold;
  font-style: italic;
}

00:00:01.000 --> 00:00:04.000
<c.cyan.bg_black>Cyan</c> <c.shout>Loud</c>
";
        let doc = parse_vtt(vtt).unwrap();
        assert_eq!(
            doc.styles[0].primary_color,
            AssColor::rgba(255, 238, 0, 255)
        );
        assert_eq!(doc.styles[0].font_name, "Inter");

        let spans = &doc.events[0].spans;
        assert_eq!(spans[0].content, SpanContent::Text("Cyan".into()));
        assert!(
            spans[0]
                .overrides
                .contains(&OverrideOp::PrimaryColor([0, 255, 255]))
        );
        assert!(
            spans[0]
                .overrides
                .contains(&OverrideOp::BackColor([0, 0, 0]))
        );
        assert!(spans[0].overrides.contains(&OverrideOp::BackAlpha(255)));

        assert_eq!(spans[2].content, SpanContent::Text("Loud".into()));
        assert!(
            spans[2]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 64, 32]))
        );
        assert!(spans[2].overrides.contains(&OverrideOp::Bold(700)));
        assert!(spans[2].overrides.contains(&OverrideOp::Italic(true)));
    }

    #[test]
    fn parses_cue_settings_align_line_position_size() {
        let vtt = "\
WEBVTT

00:00:01.000 --> 00:00:02.000 align:start line:10% position:20%,line-left size:60%
Top left box

00:00:03.000 --> 00:00:04.000 align:end line:-1
Bottom right
";
        let doc = parse_vtt(vtt).unwrap();
        assert_eq!(doc.events.len(), 2);

        let e0 = &doc.events[0];
        assert_eq!(e0.alignment_override, Some(7));
        assert_eq!(
            e0.vtt_box,
            Some(VttBoxLayout {
                size_fraction: 0.6,
                position_fraction: Some(0.2),
                line_fraction: Some(0.1),
            })
        );

        let e1 = &doc.events[1];
        assert_eq!(e1.alignment_override, Some(3));
        assert_eq!(e1.vtt_box.unwrap().line_fraction, Some(1.0));
    }

    #[test]
    fn parses_voice_lang_ruby_timestamps_and_entities() {
        let vtt = "\
WEBVTT

00:00:10.000 --> 00:00:15.000
<v Alice><b>Hi</b> &amp; &lt;welcome&gt;&nbsp;&lrm;&rlm;<00:00:11.500><i>later</i> <lang ja><ruby>漢<rt>かん</rt></ruby></lang>
";
        let doc = parse_vtt(vtt).unwrap();
        let spans = &doc.events[0].spans;

        assert_eq!(spans[0].content, SpanContent::Text("Hi".into()));
        assert_eq!(spans[0].overrides, vec![OverrideOp::Bold(700)]);
        assert_eq!(spans[0].reveal_offset_ms, None);

        assert_eq!(
            spans[1].content,
            SpanContent::Text(" & <welcome>\u{00A0}\u{200E}\u{200F}".into())
        );
        assert_eq!(spans[1].reveal_offset_ms, None);

        assert_eq!(spans[2].content, SpanContent::Text("later".into()));
        assert_eq!(spans[2].overrides, vec![OverrideOp::Italic(true)]);
        assert_eq!(spans[2].reveal_offset_ms, Some(1500));

        let ruby_text: String = spans[3..]
            .iter()
            .filter_map(|s| match &s.content {
                SpanContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ruby_text, " 漢かん");
    }

    #[test]
    fn fails_open_on_malformed_tags_and_entities() {
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000\n<unknown>Keep &unknown; 1 < 2 <b>ok</b> <unclosed\n";
        let doc = parse_vtt(vtt).unwrap();
        let text: String = doc.events[0]
            .spans
            .iter()
            .filter_map(|s| match &s.content {
                SpanContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "<unknown>Keep &unknown; 1 < 2 ok <unclosed");
        assert!(
            doc.events[0]
                .spans
                .iter()
                .any(|s| s.content == SpanContent::Text("ok".into())
                    && s.overrides == vec![OverrideOp::Bold(700)])
        );
    }

    #[test]
    fn parses_all_w3c_default_color_and_background_classes() {
        let vtt = "\
WEBVTT

00:00:01.000 --> 00:00:02.000
<c.white.bg_black>W</c><c.lime.bg_blue>L</c><c.red.bg_yellow>R</c><c.magenta.bg_cyan>M</c>
";
        let doc = parse_vtt(vtt).unwrap();
        let spans = &doc.events[0].spans;
        assert_eq!(spans.len(), 4);
        assert!(
            spans[0]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 255, 255]))
        );
        assert!(
            spans[0]
                .overrides
                .contains(&OverrideOp::BackColor([0, 0, 0]))
        );
        assert!(
            spans[1]
                .overrides
                .contains(&OverrideOp::PrimaryColor([0, 255, 0]))
        );
        assert!(
            spans[1]
                .overrides
                .contains(&OverrideOp::BackColor([0, 0, 255]))
        );
        assert!(
            spans[2]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 0, 0]))
        );
        assert!(
            spans[2]
                .overrides
                .contains(&OverrideOp::BackColor([255, 255, 0]))
        );
        assert!(
            spans[3]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 0, 255]))
        );
        assert!(
            spans[3]
                .overrides
                .contains(&OverrideOp::BackColor([0, 255, 255]))
        );
    }

    #[test]
    fn parses_empty_valid_webvtt() {
        let doc = parse_vtt("WEBVTT").unwrap();
        assert_eq!(doc.format, TextFormat::Vtt);
        assert!(doc.events.is_empty());
    }

    #[test]
    fn handles_many_unclosed_tags_and_entities_in_linear_time() {
        let lts = "<".repeat(30_000);
        let vtt = format!("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n<b>hi</b>{lts}\n");
        let doc = parse_vtt(&vtt).unwrap();
        let combined: String = doc.events[0]
            .spans
            .iter()
            .filter_map(|s| match &s.content {
                SpanContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(combined, format!("hi{lts}"));

        let trailing_gt = format!("{}>", "<".repeat(30_000));
        let vtt2 = format!("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n{trailing_gt}\n");
        let doc2 = parse_vtt(&vtt2).unwrap();
        assert_eq!(
            doc2.events[0].spans[0].content,
            SpanContent::Text(trailing_gt)
        );

        let amps = "&".repeat(30_000);
        let vtt3 = format!("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n{amps}\n");
        let doc3 = parse_vtt(&vtt3).unwrap();
        assert_eq!(doc3.events[0].spans[0].content, SpanContent::Text(amps));
    }

    #[test]
    fn rejects_non_ascii_hex_and_non_finite_rgba_css_colors() {
        assert_eq!(parse_css_color("#漢"), None);
        assert_eq!(parse_css_color("#😀"), None);
        assert_eq!(parse_css_color("#漢字"), None);
        assert_eq!(parse_css_color("#😀😀"), None);
        assert_eq!(parse_css_color("#éa"), None);
        assert_eq!(parse_css_color("rgba(255, 0, 0, NaN)"), None);
        assert_eq!(parse_css_color("rgba(255, 0, 0, inf)"), None);
        assert_eq!(parse_css_color("rgba(255, 0, 0, -inf)"), None);
        assert_eq!(
            parse_css_color("rgba(255, 0, 0, 0.5)"),
            Some(AssColor::rgba(255, 0, 0, 128))
        );

        let vtt = "\
WEBVTT

STYLE
::cue { color: #漢; background-color: rgba(255, 0, 0, NaN); }

00:00:01.000 --> 00:00:02.000
Safe
";
        let doc = parse_vtt(vtt).unwrap();
        assert_eq!(doc.events.len(), 1);
        assert_eq!(
            doc.styles[0].primary_color,
            TextStyle::default().primary_color
        );
    }
}
