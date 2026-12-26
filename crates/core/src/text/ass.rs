//! Zero-dependency full ASS/SSA (`.ass` / `.ssa`) parser.
//!
//! Supports all standard ASS/SSA sections and Tier 1–4 override tags:
//! - `[Script Info]`: `PlayResX`, `PlayResY`, `LayoutResX`, `LayoutResY`,
//!   `ScaledBorderAndShadow` (defaults to `true`), `WrapStyle`, `Collisions`, `Timer`.
//! - `[V4+ Styles]` (ASS) and `[V4 Styles]` (legacy SSA, including SSA->ASS alignment
//!   mapping and decimal integer colors) with dynamic `Format:` header parsing.
//! - `[Events]`: `Dialogue:` lines with dynamic `Format:` header, centisecond timestamps,
//!   and `Effect` column (`Banner`, `Scroll up`, `Scroll down`).
//! - `[Fonts]`: `fontname:` + ASS UUencoded font payloads.
//! - Full override tag parser (`{...}` blocks, `\N`, `\n`, `\h`, event-level tags,
//!   inline span overrides, nested `\t(...)` transforms, karaoke `\k`/`\kf`/`\K`/`\ko`/`\kt`,
//!   and `\p<scale>` vector drawing spans).
//! - Vector drawing path parser (`parse_ass_drawing`) supporting `m`, `n`, `l`, `b`, `s`, `p`, `c`.

use std::borrow::Cow;

use crate::encode::EncodeError;
use crate::text::ir::{
    AnimatedTransform, AssColor, BorderStyle, ClipShape, ClipSpec, DrawingCommand, EmbeddedFont,
    EventEffect, FadeEffect, KaraokeKind, KaraokeTiming, MoveEffect, OverrideOp,
    ParsedTextDocument, ScriptInfo, SpanContent, StyledSpan, TextFormat, TextStyle,
    TimedTextEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    ScriptInfo,
    V4PlusStyles,
    V4Styles,
    Events,
    Fonts,
    Other,
}

const DEFAULT_V4PLUS_STYLE_FORMAT: &[&str] = &[
    "name",
    "fontname",
    "fontsize",
    "primarycolour",
    "secondarycolour",
    "outlinecolour",
    "backcolour",
    "bold",
    "italic",
    "underline",
    "strikeout",
    "scalex",
    "scaley",
    "spacing",
    "angle",
    "borderstyle",
    "outline",
    "shadow",
    "alignment",
    "marginl",
    "marginr",
    "marginv",
    "encoding",
];

const DEFAULT_V4_STYLE_FORMAT: &[&str] = &[
    "name",
    "fontname",
    "fontsize",
    "primarycolour",
    "secondarycolour",
    "tertiarycolour",
    "backcolour",
    "bold",
    "italic",
    "borderstyle",
    "outline",
    "shadow",
    "alignment",
    "marginl",
    "marginr",
    "marginv",
    "alphalevel",
    "encoding",
];

const DEFAULT_EVENT_FORMAT: &[&str] = &[
    "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
];

/// Parse an ASS/SSA (`.ass` or `.ssa`) subtitle document into the shared text IR.
pub fn parse_ass(input: &str) -> Result<ParsedTextDocument, EncodeError> {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = normalize_newlines(stripped);

    let mut section = Section::None;
    let mut script_info = ScriptInfo::default();
    let mut styles = Vec::new();
    let mut events = Vec::new();
    let mut embedded_fonts = Vec::new();

    let mut style_format: Option<Vec<String>> = None;
    let mut event_format: Option<Vec<String>> = None;

    let mut cur_font_name: Option<String> = None;
    let mut cur_font_encoded = String::new();

    for raw_line in normalized.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Section header `[...]` (when inside `[Fonts]`, guard against UUencoded lines
        // that happen to start with `[` (ASCII 91) and end with `]` (ASCII 93)).
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let name = trimmed[1..trimmed.len() - 1].trim();
            let looks_like_header = section != Section::Fonts
                || (!name.is_empty()
                    && name.len() <= 48
                    && name.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || b == b' '
                            || b == b'+'
                            || b == b'-'
                            || b == b'_'
                    }));
            if looks_like_header {
                if section == Section::Fonts {
                    flush_embedded_font(
                        &mut cur_font_name,
                        &mut cur_font_encoded,
                        &mut embedded_fonts,
                    );
                }
                section = if name.eq_ignore_ascii_case("Script Info") {
                    Section::ScriptInfo
                } else if name.eq_ignore_ascii_case("V4+ Styles") {
                    style_format = None;
                    Section::V4PlusStyles
                } else if name.eq_ignore_ascii_case("V4 Styles") {
                    style_format = None;
                    Section::V4Styles
                } else if name.eq_ignore_ascii_case("Events") {
                    event_format = None;
                    Section::Events
                } else if name.eq_ignore_ascii_case("Fonts") {
                    Section::Fonts
                } else {
                    Section::Other
                };
                continue;
            }
        }

        // Handle `[Fonts]` separately because UUencoded payloads may start with `;` (ASCII 59)!
        if section == Section::Fonts {
            if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "fontname:") {
                flush_embedded_font(&mut cur_font_name, &mut cur_font_encoded, &mut embedded_fonts);
                cur_font_name = Some(rest.trim().to_string());
            } else if cur_font_name.is_some() {
                cur_font_encoded.push_str(trimmed);
            }
            continue;
        }

        // Comments in non-font sections.
        if trimmed.starts_with(';') || trimmed.starts_with("!:") {
            continue;
        }

        match section {
            Section::ScriptInfo => parse_script_info_line(trimmed, &mut script_info),
            Section::V4PlusStyles | Section::V4Styles => {
                let is_ssa = section == Section::V4Styles;
                if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Format:") {
                    style_format = Some(parse_format_header(rest));
                } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Style:") {
                    let cols: Vec<&str> = match &style_format {
                        Some(fmt) => fmt.iter().map(String::as_str).collect(),
                        None if is_ssa => DEFAULT_V4_STYLE_FORMAT.to_vec(),
                        None => DEFAULT_V4PLUS_STYLE_FORMAT.to_vec(),
                    };
                    if let Some(style) = parse_style_line(rest, &cols, is_ssa) {
                        styles.push(style);
                    }
                }
            }
            Section::Events => {
                if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Format:") {
                    event_format = Some(parse_format_header(rest));
                } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Dialogue:") {
                    let cols: Vec<&str> = match &event_format {
                        Some(fmt) => fmt.iter().map(String::as_str).collect(),
                        None => DEFAULT_EVENT_FORMAT.to_vec(),
                    };
                    if let Some(ev) = parse_dialogue_line(rest, &cols) {
                        events.push(ev);
                    }
                }
            }
            Section::None | Section::Other | Section::Fonts => {}
        }
    }

    if section == Section::Fonts {
        flush_embedded_font(&mut cur_font_name, &mut cur_font_encoded, &mut embedded_fonts);
    }

    Ok(ParsedTextDocument {
        format: TextFormat::Ass,
        script_info,
        styles,
        events,
        embedded_fonts,
    })
}

/// Parse an ASS `\p` vector drawing (or vector `\clip`/`\iclip`) command string.
pub fn parse_ass_drawing(input: &str) -> Vec<DrawingCommand> {
    let mut commands = Vec::new();
    let mut cur_cmd: Option<u8> = None;
    let mut coords: Vec<f32> = Vec::new();

    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Skip whitespace and stray separators.
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let b = bytes[i];
        if b.is_ascii_alphabetic() {
            let cmd = b.to_ascii_lowercase();
            i += 1;
            // Skip any extra trailing letters on an unknown command word.
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            coords.clear();
            match cmd {
                b'm' | b'n' | b'l' | b'b' | b's' | b'p' => {
                    cur_cmd = Some(cmd);
                }
                b'c' => {
                    commands.push(DrawingCommand::SplineClose);
                    cur_cmd = None;
                }
                _ => {
                    cur_cmd = None;
                }
            }
            continue;
        }

        // Try to read a floating-point number (supports sign, decimal point, and exponent).
        let num_start = i;
        if bytes[i] == b'+' || bytes[i] == b'-' {
            i += 1;
        }
        let mut has_digit = false;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digit = true;
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                has_digit = true;
                i += 1;
            }
        }
        if has_digit && i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
            let exp_save = i;
            i += 1;
            if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                i += 1;
            }
            let mut exp_digits = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                exp_digits = true;
                i += 1;
            }
            if !exp_digits {
                i = exp_save;
            }
        }

        if !has_digit {
            // Skip unrecognized punctuation to guarantee forward progress.
            i = num_start + 1;
            continue;
        }

        if let Ok(val) = input[num_start..i].parse::<f32>() {
            if val.is_finite() {
                coords.push(val);
            }
        }

        match cur_cmd {
            Some(b'm') if coords.len() == 2 => {
                commands.push(DrawingCommand::MoveTo(coords[0], coords[1]));
                coords.clear();
            }
            Some(b'n') if coords.len() == 2 => {
                commands.push(DrawingCommand::MoveNoClose(coords[0], coords[1]));
                coords.clear();
            }
            Some(b'l') if coords.len() == 2 => {
                commands.push(DrawingCommand::LineTo(coords[0], coords[1]));
                coords.clear();
            }
            Some(b'b') if coords.len() == 6 => {
                commands.push(DrawingCommand::CubicTo(
                    coords[0], coords[1], coords[2], coords[3], coords[4], coords[5],
                ));
                coords.clear();
            }
            Some(b's') if coords.len() == 2 => {
                commands.push(DrawingCommand::SplineStart(coords[0], coords[1]));
                coords.clear();
                // Subsequent pairs after `s` are spline continuation points.
                cur_cmd = Some(b'p');
            }
            Some(b'p') if coords.len() == 2 => {
                commands.push(DrawingCommand::SplinePoint(coords[0], coords[1]));
                coords.clear();
            }
            _ => {}
        }
    }

    commands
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

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        if s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return Some(&s[prefix.len()..]);
        }
    }
    None
}

fn parse_format_header(rest: &str) -> Vec<String> {
    rest.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .collect()
}

fn parse_script_info_line(line: &str, info: &mut ScriptInfo) {
    let Some((key, val)) = line.split_once(':') else {
        return;
    };
    let key = key.trim();
    let val = val.trim();

    if key.eq_ignore_ascii_case("PlayResX") {
        if let Ok(v) = val.parse::<f32>() {
            if v.is_finite() && v > 0.0 {
                info.play_res_x = Some(v);
            }
        }
    } else if key.eq_ignore_ascii_case("PlayResY") {
        if let Ok(v) = val.parse::<f32>() {
            if v.is_finite() && v > 0.0 {
                info.play_res_y = Some(v);
            }
        }
    } else if key.eq_ignore_ascii_case("LayoutResX") {
        if let Ok(v) = val.parse::<f32>() {
            if v.is_finite() && v > 0.0 {
                info.layout_res_x = Some(v);
            }
        }
    } else if key.eq_ignore_ascii_case("LayoutResY") {
        if let Ok(v) = val.parse::<f32>() {
            if v.is_finite() && v > 0.0 {
                info.layout_res_y = Some(v);
            }
        }
    } else if key.eq_ignore_ascii_case("ScaledBorderAndShadow") {
        if val.eq_ignore_ascii_case("yes") || val.eq_ignore_ascii_case("true") {
            info.scaled_border_and_shadow = true;
        } else if val.eq_ignore_ascii_case("no") || val.eq_ignore_ascii_case("false") {
            info.scaled_border_and_shadow = false;
        } else if let Ok(n) = val.parse::<i32>() {
            info.scaled_border_and_shadow = n != 0;
        }
    } else if key.eq_ignore_ascii_case("WrapStyle") {
        if let Ok(w) = val.parse::<u8>() {
            if w <= 3 {
                info.wrap_style = w;
            }
        }
    } else if key.eq_ignore_ascii_case("Collisions") {
        info.collisions_reverse = val.eq_ignore_ascii_case("Reverse");
    } else if key.eq_ignore_ascii_case("Timer") {
        let dot_val = val.replace(',', ".");
        if let Ok(t) = dot_val.parse::<f32>() {
            if t.is_finite() && t > 0.0 {
                info.timer = t;
            }
        }
    }
}

fn parse_style_line(rest: &str, cols: &[&str], is_ssa: bool) -> Option<TextStyle> {
    let values: Vec<&str> = rest.split(',').collect();
    if values.is_empty() {
        return None;
    }

    let mut style = TextStyle::default();
    let mut alpha_level: Option<u8> = None;

    for (idx, col) in cols.iter().enumerate() {
        let Some(raw) = values.get(idx) else {
            break;
        };
        let v = raw.trim();
        match *col {
            "name" => {
                if !v.is_empty() {
                    style.name = v.to_string();
                }
            }
            "fontname" => {
                if !v.is_empty() {
                    style.font_name = v.to_string();
                }
            }
            "fontsize" => {
                if let Ok(sz) = v.parse::<f32>() {
                    if sz.is_finite() && sz > 0.0 {
                        style.font_size = sz;
                    }
                }
            }
            "primarycolour" | "primarycolor" => {
                if let Some(c) = parse_ass_style_color(v) {
                    style.primary_color = c;
                }
            }
            "secondarycolour" | "secondarycolor" => {
                if let Some(c) = parse_ass_style_color(v) {
                    style.secondary_color = c;
                }
            }
            "outlinecolour" | "outlinecolor" | "tertiarycolour" | "tertiarycolor" => {
                if let Some(c) = parse_ass_style_color(v) {
                    style.outline_color = c;
                }
            }
            "backcolour" | "backcolor" => {
                if let Some(c) = parse_ass_style_color(v) {
                    style.back_color = c;
                }
            }
            "bold" => {
                if let Ok(b) = v.parse::<i32>() {
                    style.bold = parse_ass_bold(b);
                }
            }
            "italic" => {
                if let Ok(n) = v.parse::<i32>() {
                    style.italic = n != 0;
                }
            }
            "underline" => {
                if let Ok(n) = v.parse::<i32>() {
                    style.underline = n != 0;
                }
            }
            "strikeout" => {
                if let Ok(n) = v.parse::<i32>() {
                    style.strikeout = n != 0;
                }
            }
            "scalex" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() && f >= 0.0 {
                        style.scale_x = f;
                    }
                }
            }
            "scaley" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() && f >= 0.0 {
                        style.scale_y = f;
                    }
                }
            }
            "spacing" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() {
                        style.spacing = f;
                    }
                }
            }
            "angle" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() {
                        style.angle_z = f;
                    }
                }
            }
            "borderstyle" => {
                if let Ok(n) = v.parse::<i32>() {
                    style.border_style = match n {
                        3 => BorderStyle::OpaqueBox,
                        4 => BorderStyle::OpaqueBoxNoShadow,
                        _ => BorderStyle::OutlineAndShadow,
                    };
                }
            }
            "outline" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() && f >= 0.0 {
                        style.outline_x = f;
                        style.outline_y = f;
                    }
                }
            }
            "shadow" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() && f >= 0.0 {
                        style.shadow_x = f;
                        style.shadow_y = f;
                    }
                }
            }
            "alignment" => {
                if let Ok(n) = v.parse::<u8>() {
                    if is_ssa {
                        if let Some(mapped) = ssa_to_ass_alignment(n) {
                            style.alignment = mapped;
                        }
                    } else if (1..=9).contains(&n) {
                        style.alignment = n;
                    }
                }
            }
            "marginl" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() {
                        style.margin_l = f;
                    }
                }
            }
            "marginr" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() {
                        style.margin_r = f;
                    }
                }
            }
            "marginv" => {
                if let Ok(f) = v.parse::<f32>() {
                    if f.is_finite() {
                        style.margin_v = f;
                    }
                }
            }
            "alphalevel" => {
                if let Ok(n) = v.parse::<i32>() {
                    alpha_level = Some(n.clamp(0, 255) as u8);
                }
            }
            _ => {}
        }
    }

    // Legacy SSA `AlphaLevel` (inverted ASS alpha 0=opaque..255=transparent) applies to colors
    // when non-zero (preserving any explicit alpha encoded in `&HAABBGGRR` when AlphaLevel is 0).
    if is_ssa {
        if let Some(a_inv) = alpha_level {
            if a_inv > 0 {
                let rgba_a = 255 - a_inv;
                style.primary_color.a = rgba_a;
                style.secondary_color.a = rgba_a;
                style.outline_color.a = rgba_a;
                style.back_color.a = rgba_a;
            }
        }
    }

    Some(style)
}

fn parse_ass_bold(val: i32) -> u16 {
    if val == 0 {
        400
    } else if val >= 100 {
        val.min(900) as u16
    } else {
        // `-1`, `1`, or any small non-zero integer means bold (700).
        700
    }
}

/// Parse `&HAABBGGRR` / `&HBBGGRR` or legacy SSA decimal integer color.
/// Alpha is inverted (`rgba_a = 255 - ass_a`).
fn parse_ass_style_color(raw: &str) -> Option<AssColor> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    let val: u32 = if let Some(hex_raw) = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .or_else(|| s.strip_prefix("H"))
        .or_else(|| s.strip_prefix("h"))
    {
        let hex = hex_raw.trim_end_matches('&').trim();
        if hex.is_empty() {
            return None;
        }
        // Take up to the last 8 hex digits (matching libass/strtoul wrapping behavior).
        let hex = if hex.len() > 8 {
            &hex[hex.len() - 8..]
        } else {
            hex
        };
        u32::from_str_radix(hex, 16).ok()?
    } else {
        let signed = s.parse::<i64>().ok()?;
        signed as u32
    };

    let r = (val & 0xFF) as u8;
    let g = ((val >> 8) & 0xFF) as u8;
    let b = ((val >> 16) & 0xFF) as u8;
    let ass_a = ((val >> 24) & 0xFF) as u8;
    Some(AssColor::rgba(r, g, b, 255 - ass_a))
}

fn ssa_to_ass_alignment(ssa: u8) -> Option<u8> {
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

fn parse_dialogue_line(rest: &str, cols: &[&str]) -> Option<TimedTextEvent> {
    if cols.is_empty() {
        return None;
    }

    // `Text` is the final field and may contain arbitrary commas.
    let parts: Vec<&str> = rest.splitn(cols.len(), ',').collect();

    let mut layer: i32 = 0;
    let mut start_ms: Option<u32> = None;
    let mut end_ms: Option<u32> = None;
    let mut style_name = "Default".to_string();
    let mut margin_l = 0.0f32;
    let mut margin_r = 0.0f32;
    let mut margin_v = 0.0f32;
    let mut effect = EventEffect::None;
    let mut text = "";

    for (idx, col) in cols.iter().enumerate() {
        let Some(&raw) = parts.get(idx) else {
            break;
        };
        match *col {
            "layer" => {
                if let Ok(n) = raw.trim().parse::<i32>() {
                    layer = n;
                }
            }
            "start" => {
                start_ms = parse_ass_timestamp(raw);
            }
            "end" => {
                end_ms = parse_ass_timestamp(raw);
            }
            "style" => {
                let s = raw.trim();
                if !s.is_empty() {
                    style_name = s.to_string();
                }
            }
            "marginl" => {
                if let Ok(f) = raw.trim().parse::<f32>() {
                    if f.is_finite() {
                        margin_l = f;
                    }
                }
            }
            "marginr" => {
                if let Ok(f) = raw.trim().parse::<f32>() {
                    if f.is_finite() {
                        margin_r = f;
                    }
                }
            }
            "marginv" => {
                if let Ok(f) = raw.trim().parse::<f32>() {
                    if f.is_finite() {
                        margin_v = f;
                    }
                }
            }
            "effect" => {
                effect = parse_ass_effect(raw);
            }
            "text" => {
                text = raw;
            }
            _ => {}
        }
    }

    let start_ms = start_ms?;
    let end_ms = end_ms?;
    if end_ms < start_ms {
        return None;
    }

    let mut event = TimedTextEvent {
        layer,
        start_ms,
        end_ms,
        style_name,
        margin_l,
        margin_r,
        margin_v,
        effect,
        alignment_override: None,
        pos: None,
        move_effect: None,
        origin: None,
        fade: None,
        clip: None,
        wrap_style_override: None,
        spans: Vec::new(),
        forced: false,
        vtt_box: None,
    };

    parse_ass_dialogue_text(text, &mut event);
    Some(event)
}

/// Parse ASS `H:MM:SS.cc` timestamp into milliseconds.
fn parse_ass_timestamp(raw: &str) -> Option<u32> {
    let s = raw.trim();
    let (hms, ms) = if let Some(sep) = s.rfind(['.', ',']) {
        let frac = &s[sep + 1..];
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ms = match frac.len() {
            1 => (frac.as_bytes()[0] - b'0') as u32 * 100,
            2 => {
                ((frac.as_bytes()[0] - b'0') as u32 * 10 + (frac.as_bytes()[1] - b'0') as u32)
                    * 10
            }
            _ => {
                (frac.as_bytes()[0] - b'0') as u32 * 100
                    + (frac.as_bytes()[1] - b'0') as u32 * 10
                    + (frac.as_bytes()[2] - b'0') as u32
            }
        };
        (&s[..sep], ms)
    } else {
        (s, 0u32)
    };

    let mut parts = hms.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let s_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let hours: u64 = h_str.trim().parse().ok()?;
    let minutes: u64 = m_str.trim().parse().ok()?;
    let seconds: u64 = s_str.trim().parse().ok()?;

    let total = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(ms as u64)?;
    u32::try_from(total).ok()
}

fn parse_ass_effect(raw: &str) -> EventEffect {
    let s = raw.trim();
    if s.is_empty() {
        return EventEffect::None;
    }

    let parts: Vec<&str> = s.split(';').map(|p| p.trim()).collect();
    let kind = parts[0];

    if kind.eq_ignore_ascii_case("Banner") {
        let delay = parts
            .get(1)
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let left_to_right = parts
            .get(2)
            .and_then(|v| v.parse::<i32>().ok())
            .map(|n| n != 0)
            .unwrap_or(false);
        let fadeaway_width = parts
            .get(3)
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        return EventEffect::Banner {
            delay,
            left_to_right,
            fadeaway_width,
        };
    }

    if kind.eq_ignore_ascii_case("Scroll up") {
        if parts.len() >= 4 {
            let y1 = parts[1].parse::<f32>().unwrap_or(0.0);
            let y2 = parts[2].parse::<f32>().unwrap_or(0.0);
            let delay = parts[3].parse::<f32>().unwrap_or(0.0);
            let fadeaway_height = parts
                .get(4)
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0);
            if y1.is_finite() && y2.is_finite() && delay.is_finite() {
                return EventEffect::ScrollUp {
                    y1,
                    y2,
                    delay,
                    fadeaway_height,
                };
            }
        }
    }

    if kind.eq_ignore_ascii_case("Scroll down") {
        if parts.len() >= 4 {
            let y1 = parts[1].parse::<f32>().unwrap_or(0.0);
            let y2 = parts[2].parse::<f32>().unwrap_or(0.0);
            let delay = parts[3].parse::<f32>().unwrap_or(0.0);
            let fadeaway_height = parts
                .get(4)
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0);
            if y1.is_finite() && y2.is_finite() && delay.is_finite() {
                return EventEffect::ScrollDown {
                    y1,
                    y2,
                    delay,
                    fadeaway_height,
                };
            }
        }
    }

    EventEffect::None
}

fn flush_embedded_font(
    cur_name: &mut Option<String>,
    encoded: &mut String,
    out: &mut Vec<EmbeddedFont>,
) {
    if let Some(name) = cur_name.take() {
        let data = decode_ass_uuencoded(encoded);
        encoded.clear();
        if !name.is_empty() && !data.is_empty() {
            out.push(EmbeddedFont { name, data });
        }
    } else {
        encoded.clear();
    }
}

/// Decode ASS `[Fonts]` UUencoded payload (4 printable ASCII chars `c - 33` -> 3 bytes,
/// handling 2-char and 3-char tail padding).
fn decode_ass_uuencoded(encoded: &str) -> Vec<u8> {
    let valid: Vec<u8> = encoded
        .bytes()
        .filter(|&b| (33..=96).contains(&b))
        .map(|b| b - 33)
        .collect();

    let mut out = Vec::with_capacity((valid.len() * 3) / 4);
    let mut chunks = valid.chunks_exact(4);
    for c in &mut chunks {
        let b0 = (c[0] << 2) | (c[1] >> 4);
        let b1 = (c[1] << 4) | (c[2] >> 2);
        let b2 = (c[2] << 6) | c[3];
        out.push(b0);
        out.push(b1);
        out.push(b2);
    }

    let rem = chunks.remainder();
    match rem.len() {
        2 => {
            out.push((rem[0] << 2) | (rem[1] >> 4));
        }
        3 => {
            out.push((rem[0] << 2) | (rem[1] >> 4));
            out.push((rem[1] << 4) | (rem[2] >> 2));
        }
        _ => {}
    }

    out
}

#[derive(Debug, Default)]
struct AssInlineState {
    overrides: Vec<OverrideOp>,
    transforms: Vec<AnimatedTransform>,
    drawing_scale: u8,
    karaoke_cursor_ms: u32,
    karaoke: Option<KaraokeTiming>,
}

impl AssInlineState {
    fn push_override(&mut self, op: OverrideOp) {
        match &op {
            OverrideOp::Reset(_) => {
                self.overrides.clear();
                self.transforms.clear();
                self.drawing_scale = 0;
                self.overrides.push(op);
                return;
            }
            OverrideOp::Border(_) => {
                self.overrides.retain(|o| {
                    !matches!(
                        o,
                        OverrideOp::Border(_) | OverrideOp::BorderX(_) | OverrideOp::BorderY(_)
                    )
                });
            }
            OverrideOp::Shadow(_) => {
                self.overrides.retain(|o| {
                    !matches!(
                        o,
                        OverrideOp::Shadow(_) | OverrideOp::ShadowX(_) | OverrideOp::ShadowY(_)
                    )
                });
            }
            OverrideOp::AllAlpha(_) => {
                self.overrides.retain(|o| {
                    !matches!(
                        o,
                        OverrideOp::AllAlpha(_)
                            | OverrideOp::PrimaryAlpha(_)
                            | OverrideOp::SecondaryAlpha(_)
                            | OverrideOp::OutlineAlpha(_)
                            | OverrideOp::BackAlpha(_)
                    )
                });
            }
            other => {
                let disc = std::mem::discriminant(other);
                self.overrides
                    .retain(|o| std::mem::discriminant(o) != disc);
            }
        }
        self.overrides.push(op);
    }

    fn remove_override_matching(&mut self, pred: impl Fn(&OverrideOp) -> bool) {
        self.overrides.retain(|o| !pred(o));
    }
}

fn parse_ass_dialogue_text(text: &str, event: &mut TimedTextEvent) {
    let mut state = AssInlineState::default();
    let mut buf = String::new();
    let bytes = text.as_bytes();
    let mut pos = 0;
    let mut no_more_close_brace = false;

    while pos < bytes.len() {
        match bytes[pos] {
            b'{' => {
                if !no_more_close_brace {
                    if let Some(close_rel) = text[pos + 1..].find('}') {
                        flush_ass_buffer(&mut buf, &state, &mut event.spans);
                        let block = &text[pos + 1..pos + 1 + close_rel];
                        parse_override_block(block, event, &mut state);
                        pos = pos + 1 + close_rel + 1;
                        continue;
                    }
                    no_more_close_brace = true;
                }
                // Unclosed `{`: fail-open and keep as literal text.
                buf.push('{');
                pos += 1;
            }
            b'\\' if state.drawing_scale == 0 && pos + 1 < bytes.len() => {
                match bytes[pos + 1] {
                    b'N' => {
                        flush_ass_buffer(&mut buf, &state, &mut event.spans);
                        event.spans.push(StyledSpan {
                            content: SpanContent::HardBreak,
                            overrides: Vec::new(),
                            transforms: Vec::new(),
                            karaoke: None,
                            reveal_offset_ms: None,
                        });
                        pos += 2;
                    }
                    b'n' => {
                        flush_ass_buffer(&mut buf, &state, &mut event.spans);
                        event.spans.push(StyledSpan {
                            content: SpanContent::SoftBreak,
                            overrides: Vec::new(),
                            transforms: Vec::new(),
                            karaoke: None,
                            reveal_offset_ms: None,
                        });
                        pos += 2;
                    }
                    b'h' => {
                        buf.push('\u{00A0}');
                        pos += 2;
                    }
                    _ => {
                        buf.push('\\');
                        pos += 1;
                    }
                }
            }
            _ => {
                let ch = text[pos..].chars().next().unwrap();
                buf.push(ch);
                pos += ch.len_utf8();
            }
        }
    }

    flush_ass_buffer(&mut buf, &state, &mut event.spans);
}

fn flush_ass_buffer(buf: &mut String, state: &AssInlineState, spans: &mut Vec<StyledSpan>) {
    if buf.is_empty() {
        return;
    }
    let raw = std::mem::take(buf);
    let content = if state.drawing_scale > 0 {
        SpanContent::Drawing {
            scale: state.drawing_scale,
            commands: parse_ass_drawing(&raw),
        }
    } else {
        SpanContent::Text(raw)
    };
    spans.push(StyledSpan {
        content,
        overrides: state.overrides.clone(),
        transforms: state.transforms.clone(),
        karaoke: state.karaoke,
        reveal_offset_ms: None,
    });
}

/// Split an override block `{...}` (or `\t(...)` tag section) into individual `\tag` slices,
/// preserving nested parentheses inside `\t(...)`, `\clip(...)`, etc.
fn split_override_tags(block: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let bytes = block.as_bytes();
    let Some(first_slash) = block.find('\\') else {
        return tags;
    };

    let mut start = first_slash;
    let mut i = first_slash + 1;
    let mut paren_depth: usize = 0;
    let mut track_parens = is_paren_tag(&block[start + 1..]);

    while i < bytes.len() {
        match bytes[i] {
            b'(' if track_parens => {
                paren_depth += 1;
                i += 1;
            }
            b')' if track_parens => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'\\' if paren_depth == 0 => {
                tags.push(&block[start + 1..i]);
                start = i;
                i += 1;
                track_parens = is_paren_tag(&block[start + 1..]);
            }
            _ => {
                i += 1;
            }
        }
    }

    if start + 1 <= bytes.len() {
        tags.push(&block[start + 1..]);
    }
    tags
}

fn is_paren_tag(tag_start: &str) -> bool {
    const PAREN_PREFIXES: &[&str] = &[
        "t(", "pos(", "move(", "org(", "fade(", "fad(", "iclip(", "clip(",
    ];
    PAREN_PREFIXES.iter().any(|p| tag_start.starts_with(p))
}

fn parse_override_block(block: &str, event: &mut TimedTextEvent, state: &mut AssInlineState) {
    for tag in split_override_tags(block) {
        apply_single_tag(tag, Some(event), state, None);
    }
}

/// Parse and apply a single ASS override tag (without its leading `\`).
/// When `transform_ops` is `Some(vec)`, inline ops (and `\clip`/`\iclip`) are appended
/// to `transform_ops` instead of mutating `state`/`event`.
fn apply_single_tag(
    raw_tag: &str,
    mut event: Option<&mut TimedTextEvent>,
    state: &mut AssInlineState,
    mut transform_ops: Option<&mut Vec<OverrideOp>>,
) {
    let tag = raw_tag.trim();
    if tag.is_empty() {
        return;
    }

    // 1. Animated `\t([t1,t2,][accel,]tags)` (not nested inside another `\t`).
    if let Some(rest) = tag.strip_prefix("t(") {
        if transform_ops.is_none() {
            if let Some(tr) = parse_transform_tag(rest) {
                state.transforms.push(tr);
            }
        }
        return;
    }

    // 2. Parenthesized event-level tags (and animatable `\clip`/`\iclip`).
    if let Some(rest) = tag.strip_prefix("pos(") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.pos.is_none() && ev.move_effect.is_none() {
                if let Some(args) = extract_paren_body(rest) {
                    let nums = parse_f32_args(args);
                    if nums.len() >= 2 {
                        ev.pos = Some((nums[0], nums[1]));
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("move(") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.pos.is_none() && ev.move_effect.is_none() {
                if let Some(args) = extract_paren_body(rest) {
                    let nums = parse_f32_args(args);
                    if nums.len() >= 4 {
                        let (t1, t2) = if nums.len() >= 6 {
                            (Some(nums[4].round() as i32), Some(nums[5].round() as i32))
                        } else {
                            (None, None)
                        };
                        ev.move_effect = Some(MoveEffect {
                            x1: nums[0],
                            y1: nums[1],
                            x2: nums[2],
                            y2: nums[3],
                            t1,
                            t2,
                        });
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("org(") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.origin.is_none() {
                if let Some(args) = extract_paren_body(rest) {
                    let nums = parse_f32_args(args);
                    if nums.len() >= 2 {
                        ev.origin = Some((nums[0], nums[1]));
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fade(") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.fade.is_none() {
                if let Some(args) = extract_paren_body(rest) {
                    let nums = parse_i32_args(args);
                    if nums.len() >= 7 {
                        ev.fade = Some(FadeEffect::Complex {
                            a1: nums[0].clamp(0, 255) as u8,
                            a2: nums[1].clamp(0, 255) as u8,
                            a3: nums[2].clamp(0, 255) as u8,
                            t1: nums[3],
                            t2: nums[4],
                            t3: nums[5],
                            t4: nums[6],
                        });
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fad(") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.fade.is_none() {
                if let Some(args) = extract_paren_body(rest) {
                    let nums = parse_i32_args(args);
                    if nums.len() >= 2 {
                        ev.fade = Some(FadeEffect::Simple {
                            fade_in_ms: nums[0].max(0) as u32,
                            fade_out_ms: nums[1].max(0) as u32,
                        });
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("iclip(") {
        if let Some(args) = extract_paren_body(rest) {
            if let Some(spec) = parse_clip_spec(args, true) {
                if let Some(ops) = transform_ops.as_deref_mut() {
                    ops.push(OverrideOp::Clip(spec));
                } else if let Some(ev) = event.as_deref_mut() {
                    ev.clip = Some(spec);
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("clip(") {
        if let Some(args) = extract_paren_body(rest) {
            if let Some(spec) = parse_clip_spec(args, false) {
                if let Some(ops) = transform_ops.as_deref_mut() {
                    ops.push(OverrideOp::Clip(spec));
                } else if let Some(ev) = event.as_deref_mut() {
                    ev.clip = Some(spec);
                }
            }
        }
        return;
    }

    // Helper closure to emit an OverrideOp to either `\t` or `state`.
    let mut emit_op = |op: OverrideOp| {
        if let Some(ops) = transform_ops.as_deref_mut() {
            ops.push(op);
        } else {
            state.push_override(op);
        }
    };

    // 3. Longest-prefix matched tags.
    if let Some(rest) = tag.strip_prefix("alpha") {
        if let Some(a) = parse_override_alpha(rest) {
            emit_op(OverrideOp::AllAlpha(a));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| {
                matches!(
                    o,
                    OverrideOp::AllAlpha(_)
                        | OverrideOp::PrimaryAlpha(_)
                        | OverrideOp::SecondaryAlpha(_)
                        | OverrideOp::OutlineAlpha(_)
                        | OverrideOp::BackAlpha(_)
                )
            });
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("an") {
        if let Some(ev) = event.as_deref_mut() {
            if ev.alignment_override.is_none() {
                if let Some(n) = parse_leading_i32(rest) {
                    if (1..=9).contains(&n) {
                        ev.alignment_override = Some(n as u8);
                    }
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('a') {
        if rest.is_empty() || rest.as_bytes()[0].is_ascii_digit() {
            if let Some(ev) = event.as_deref_mut() {
                if ev.alignment_override.is_none() {
                    if let Some(n) = parse_leading_i32(rest) {
                        if let Ok(ssa) = u8::try_from(n) {
                            if let Some(mapped) = ssa_to_ass_alignment(ssa) {
                                ev.alignment_override = Some(mapped);
                            }
                        }
                    }
                }
            }
            return;
        }
    }

    if let Some(rest) = tag.strip_prefix("blur") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::Blur(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::Blur(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("bord") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::Border(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| {
                matches!(
                    o,
                    OverrideOp::Border(_) | OverrideOp::BorderX(_) | OverrideOp::BorderY(_)
                )
            });
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("be") {
        if let Some(n) = parse_leading_f32(rest) {
            let clamped = n.round().clamp(0.0, 127.0) as u8;
            emit_op(OverrideOp::BlurEdges(clamped));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::BlurEdges(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("xbord") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::BorderX(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::BorderX(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("ybord") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::BorderY(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::BorderY(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("shad") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::Shadow(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| {
                matches!(
                    o,
                    OverrideOp::Shadow(_) | OverrideOp::ShadowX(_) | OverrideOp::ShadowY(_)
                )
            });
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("xshad") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ShadowX(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ShadowX(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("yshad") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ShadowY(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ShadowY(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fscx") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ScaleX(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ScaleX(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fscy") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ScaleY(f.max(0.0)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ScaleY(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fsp") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::Spacing(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::Spacing(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("frz") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::RotateZ(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::RotateZ(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("frx") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::RotateX(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::RotateX(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fry") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::RotateY(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::RotateY(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fr") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::RotateZ(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::RotateZ(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fax") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ShearX(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ShearX(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fay") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::ShearY(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::ShearY(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fn") {
        let name = rest.trim();
        if !name.is_empty() {
            emit_op(OverrideOp::FontName(name.to_string()));
        } else if transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::FontName(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("fs") {
        if let Some(f) = parse_leading_f32(rest) {
            if f > 0.0 {
                emit_op(OverrideOp::FontSize(f));
            }
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::FontSize(_)));
        }
        return;
    }

    if tag.starts_with("fe") {
        // Legacy Windows codepage encoding tag — ignored cleanly.
        return;
    }

    // Color overrides (`\1c`, `\2c`, `\3c`, `\4c`, `\c`).
    if let Some(rest) = tag.strip_prefix("1c") {
        if let Some(rgb) = parse_override_color(rest) {
            emit_op(OverrideOp::PrimaryColor(rgb));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::PrimaryColor(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("2c") {
        if let Some(rgb) = parse_override_color(rest) {
            emit_op(OverrideOp::SecondaryColor(rgb));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::SecondaryColor(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("3c") {
        if let Some(rgb) = parse_override_color(rest) {
            emit_op(OverrideOp::OutlineColor(rgb));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::OutlineColor(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("4c") {
        if let Some(rgb) = parse_override_color(rest) {
            emit_op(OverrideOp::BackColor(rgb));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::BackColor(_)));
        }
        return;
    }

    // Alpha overrides (`\1a`, `\2a`, `\3a`, `\4a`).
    if let Some(rest) = tag.strip_prefix("1a") {
        if let Some(a) = parse_override_alpha(rest) {
            emit_op(OverrideOp::PrimaryAlpha(a));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::PrimaryAlpha(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("2a") {
        if let Some(a) = parse_override_alpha(rest) {
            emit_op(OverrideOp::SecondaryAlpha(a));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::SecondaryAlpha(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("3a") {
        if let Some(a) = parse_override_alpha(rest) {
            emit_op(OverrideOp::OutlineAlpha(a));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::OutlineAlpha(_)));
        }
        return;
    }
    if let Some(rest) = tag.strip_prefix("4a") {
        if let Some(a) = parse_override_alpha(rest) {
            emit_op(OverrideOp::BackAlpha(a));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::BackAlpha(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('c') {
        if let Some(rgb) = parse_override_color(rest) {
            emit_op(OverrideOp::PrimaryColor(rgb));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::PrimaryColor(_)));
        }
        return;
    }

    // Drawing tags (`\pbo`, `\p`).
    if let Some(rest) = tag.strip_prefix("pbo") {
        if let Some(f) = parse_leading_f32(rest) {
            emit_op(OverrideOp::DrawingBaselineOffset(f));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::DrawingBaselineOffset(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('p') {
        if transform_ops.is_none() {
            if let Some(n) = parse_leading_i32(rest) {
                state.drawing_scale = n.clamp(0, 255) as u8;
            }
        }
        return;
    }

    // Karaoke tags (`\kf`, `\K`, `\ko`, `\kt`, `\k`).
    if let Some(rest) = tag.strip_prefix("kf").or_else(|| tag.strip_prefix('K')) {
        if transform_ops.is_none() {
            if let Some(cs) = parse_leading_i32(rest) {
                let dur_ms = (cs.max(0) as u32).saturating_mul(10);
                let start_offset_ms = state.karaoke_cursor_ms;
                state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                state.karaoke = Some(KaraokeTiming {
                    kind: KaraokeKind::Fill,
                    start_offset_ms,
                    duration_ms: dur_ms,
                });
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("ko") {
        if transform_ops.is_none() {
            if let Some(cs) = parse_leading_i32(rest) {
                let dur_ms = (cs.max(0) as u32).saturating_mul(10);
                let start_offset_ms = state.karaoke_cursor_ms;
                state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                state.karaoke = Some(KaraokeTiming {
                    kind: KaraokeKind::Outline,
                    start_offset_ms,
                    duration_ms: dur_ms,
                });
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix("kt") {
        if transform_ops.is_none() {
            if let Some(cs) = parse_leading_i32(rest) {
                state.karaoke_cursor_ms = (cs.max(0) as u32).saturating_mul(10);
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('k') {
        if transform_ops.is_none() {
            if let Some(cs) = parse_leading_i32(rest) {
                let dur_ms = (cs.max(0) as u32).saturating_mul(10);
                let start_offset_ms = state.karaoke_cursor_ms;
                state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                state.karaoke = Some(KaraokeTiming {
                    kind: KaraokeKind::Instant,
                    start_offset_ms,
                    duration_ms: dur_ms,
                });
            }
        }
        return;
    }

    // Single-letter style toggles (`\b`, `\i`, `\u`, `\s`), wrap style (`\q`), reset (`\r`).
    if let Some(rest) = tag.strip_prefix('b') {
        if let Some(n) = parse_leading_i32(rest) {
            emit_op(OverrideOp::Bold(parse_ass_bold(n)));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::Bold(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('i') {
        if let Some(n) = parse_leading_i32(rest) {
            emit_op(OverrideOp::Italic(n != 0));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::Italic(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('u') {
        if let Some(n) = parse_leading_i32(rest) {
            emit_op(OverrideOp::Underline(n != 0));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::Underline(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('s') {
        if let Some(n) = parse_leading_i32(rest) {
            emit_op(OverrideOp::StrikeOut(n != 0));
        } else if rest.trim().is_empty() && transform_ops.is_none() {
            state.remove_override_matching(|o| matches!(o, OverrideOp::StrikeOut(_)));
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('q') {
        if let Some(ev) = event.as_deref_mut() {
            if let Some(n) = parse_leading_i32(rest) {
                if (0..=3).contains(&n) {
                    ev.wrap_style_override = Some(n as u8);
                }
            }
        }
        return;
    }

    if let Some(rest) = tag.strip_prefix('r') {
        let name = rest.trim();
        let opt = if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
        emit_op(OverrideOp::Reset(opt));
    }
}

/// Extract text inside `(...)` starting right after the opening `(`.
/// Balances nested parentheses so `\clip(...)` inside `\t(...)` works properly.
fn extract_paren_body(after_open: &str) -> Option<&str> {
    let mut depth: usize = 1;
    for (idx, b) in after_open.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_open[..idx]);
                }
            }
            _ => {}
        }
    }
    // Fail open if closing `)` is missing.
    Some(after_open)
}

fn parse_transform_tag(after_open: &str) -> Option<AnimatedTransform> {
    let body = extract_paren_body(after_open)?;
    let slash_pos = body.find('\\')?;

    let prefix = &body[..slash_pos];
    let tags_part = &body[slash_pos..];

    let num_args: Vec<f32> = prefix
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok().filter(|f| f.is_finite()))
        .collect();

    let (t1_ms, t2_ms, accel) = match num_args.len() {
        0 => (None, None, 1.0),
        1 => (None, None, num_args[0]),
        2 => (
            Some(num_args[0].round() as i32),
            Some(num_args[1].round() as i32),
            1.0,
        ),
        _ => (
            Some(num_args[0].round() as i32),
            Some(num_args[1].round() as i32),
            num_args[2],
        ),
    };

    let mut ops = Vec::new();
    let mut dummy_state = AssInlineState::default();
    for inner_tag in split_override_tags(tags_part) {
        apply_single_tag(inner_tag, None, &mut dummy_state, Some(&mut ops));
    }

    if ops.is_empty() {
        return None;
    }

    Some(AnimatedTransform {
        t1_ms,
        t2_ms,
        accel,
        ops,
    })
}

fn parse_clip_spec(args: &str, inverse: bool) -> Option<ClipSpec> {
    let parts: Vec<&str> = args.split(',').map(|s| s.trim()).collect();
    if parts.len() == 4 {
        if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
            parts[0].parse::<f32>(),
            parts[1].parse::<f32>(),
            parts[2].parse::<f32>(),
            parts[3].parse::<f32>(),
        ) {
            if x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite() {
                return Some(ClipSpec {
                    inverse,
                    shape: ClipShape::Rect { x1, y1, x2, y2 },
                });
            }
        }
    }

    if parts.len() == 2 {
        if let Ok(scale) = parts[0].parse::<i32>() {
            let commands = parse_ass_drawing(parts[1]);
            if !commands.is_empty() {
                return Some(ClipSpec {
                    inverse,
                    shape: ClipShape::Vector {
                        scale: scale.clamp(1, 255) as u8,
                        commands,
                    },
                });
            }
        }
    }

    if parts.len() == 1 {
        let commands = parse_ass_drawing(parts[0]);
        if !commands.is_empty() {
            return Some(ClipSpec {
                inverse,
                shape: ClipShape::Vector { scale: 1, commands },
            });
        }
    }

    None
}

fn parse_f32_args(args: &str) -> Vec<f32> {
    args.split(',')
        .filter_map(|s| s.trim().parse::<f32>().ok().filter(|f| f.is_finite()))
        .collect()
}

fn parse_i32_args(args: &str) -> Vec<i32> {
    args.split(',')
        .filter_map(|s| {
            s.trim()
                .parse::<f32>()
                .ok()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i32)
        })
        .collect()
}

fn parse_leading_f32(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    if bytes[i] == b'+' || bytes[i] == b'-' {
        i += 1;
    }
    let mut has_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digit = true;
            i += 1;
        }
    }
    if !has_digit {
        return None;
    }
    s[..i].parse::<f32>().ok().filter(|f| f.is_finite())
}

fn parse_leading_i32(raw: &str) -> Option<i32> {
    parse_leading_f32(raw).map(|f| f.round() as i32)
}

/// Parse `&HBBGGRR&` (or `&HBBGGRR`) override color to `[r, g, b]`.
fn parse_override_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim();
    let hex_raw = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .or_else(|| s.strip_prefix("H"))
        .or_else(|| s.strip_prefix("h"))
        .unwrap_or(s);
    let hex_end = hex_raw
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if hex_end == 0 {
        return None;
    }
    let hex = &hex_raw[..hex_end];
    let hex = if hex.len() > 8 {
        &hex[hex.len() - 8..]
    } else {
        hex
    };
    let val = u32::from_str_radix(hex, 16).ok()?;
    let r = (val & 0xFF) as u8;
    let g = ((val >> 8) & 0xFF) as u8;
    let b = ((val >> 16) & 0xFF) as u8;
    Some([r, g, b])
}

/// Parse `&HAA&` (or `&HAA`) override alpha (ASS inverted `0x00` = opaque -> RGBA `255`).
fn parse_override_alpha(raw: &str) -> Option<u8> {
    let s = raw.trim();
    let hex_raw = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .or_else(|| s.strip_prefix("H"))
        .or_else(|| s.strip_prefix("h"))
        .unwrap_or(s);
    let hex_end = hex_raw
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if hex_end == 0 {
        return None;
    }
    let hex = &hex_raw[..hex_end];
    let hex = if hex.len() > 8 {
        &hex[hex.len() - 8..]
    } else {
        hex
    };
    let val = u32::from_str_radix(hex, 16).ok()?;
    let ass_a = (val & 0xFF) as u8;
    Some(255 - ass_a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuencode_ass(data: &[u8]) -> String {
        let mut out = String::new();
        let mut chunks = data.chunks_exact(3);
        for c in &mut chunks {
            let v0 = c[0] >> 2;
            let v1 = ((c[0] & 0x03) << 4) | (c[1] >> 4);
            let v2 = ((c[1] & 0x0F) << 2) | (c[2] >> 6);
            let v3 = c[2] & 0x3F;
            out.push((v0 + 33) as char);
            out.push((v1 + 33) as char);
            out.push((v2 + 33) as char);
            out.push((v3 + 33) as char);
        }
        let rem = chunks.remainder();
        match rem.len() {
            1 => {
                let v0 = rem[0] >> 2;
                let v1 = (rem[0] & 0x03) << 4;
                out.push((v0 + 33) as char);
                out.push((v1 + 33) as char);
            }
            2 => {
                let v0 = rem[0] >> 2;
                let v1 = ((rem[0] & 0x03) << 4) | (rem[1] >> 4);
                let v2 = (rem[1] & 0x0F) << 2;
                out.push((v0 + 33) as char);
                out.push((v1 + 33) as char);
                out.push((v2 + 33) as char);
            }
            _ => {}
        }
        out
    }

    #[test]
    fn parses_script_info_styles_and_dynamic_format_reordering() {
        let ass = "\u{FEFF}[Script Info]\r\n\
; Comment\r\n\
PlayResX: 1920\r\n\
PlayResY: 1080\r\n\
LayoutResX: 1280\r\n\
LayoutResY: 720\r\n\
ScaledBorderAndShadow: no\r\n\
WrapStyle: 2\r\n\
Collisions: Reverse\r\n\
Timer: 100.5\r\n\
\r\n\
[V4+ Styles]\r\n\
Format: Alignment, Name, PrimaryColour, BackColour, Bold, BorderStyle, Fontname, Fontsize, Outline, Shadow\r\n\
Style: 8, Title, &H00FF8040, &H80000000, 600, 3, Inter, 64, 3.5, 2.0\r\n\
\r\n\
[Events]\r\n\
Format: Start, End, Layer, Style, Effect, Text\r\n\
Dialogue: 0:00:01.25, 0:00:04.50, 2, Title, Banner;50;1;10,Hello, world, with commas!\r\n";

        let doc = parse_ass(ass).unwrap();
        assert_eq!(doc.format, TextFormat::Ass);
        assert_eq!(doc.script_info.play_res_x, Some(1920.0));
        assert_eq!(doc.script_info.play_res_y, Some(1080.0));
        assert_eq!(doc.script_info.layout_res_x, Some(1280.0));
        assert_eq!(doc.script_info.layout_res_y, Some(720.0));
        assert!(!doc.script_info.scaled_border_and_shadow);
        assert_eq!(doc.script_info.wrap_style, 2);
        assert!(doc.script_info.collisions_reverse);
        assert!((doc.script_info.timer - 100.5).abs() < 1e-4);

        assert_eq!(doc.styles.len(), 1);
        let st = &doc.styles[0];
        assert_eq!(st.name, "Title");
        assert_eq!(st.font_name, "Inter");
        assert_eq!(st.font_size, 64.0);
        assert_eq!(st.alignment, 8);
        // &H00FF8040 => AA=00 (rgba_a=255), BB=FF, GG=80, RR=40
        assert_eq!(st.primary_color, AssColor::rgba(0x40, 0x80, 0xFF, 255));
        // &H80000000 => AA=80 (rgba_a=127), RGB=0
        assert_eq!(st.back_color, AssColor::rgba(0, 0, 0, 127));
        assert_eq!(st.bold, 600);
        assert_eq!(st.border_style, BorderStyle::OpaqueBox);
        assert_eq!(st.outline_x, 3.5);
        assert_eq!(st.shadow_x, 2.0);

        assert_eq!(doc.events.len(), 1);
        let ev = &doc.events[0];
        assert_eq!(ev.layer, 2);
        assert_eq!(ev.start_ms, 1250);
        assert_eq!(ev.end_ms, 4500);
        assert_eq!(ev.style_name, "Title");
        assert_eq!(
            ev.effect,
            EventEffect::Banner {
                delay: 50.0,
                left_to_right: true,
                fadeaway_width: 10.0,
            }
        );
        assert_eq!(
            ev.spans[0].content,
            SpanContent::Text("Hello, world, with commas!".into())
        );
    }

    #[test]
    fn parses_legacy_v4_ssa_styles_alignments_and_decimal_colors() {
        let ssa = "\
[Script Info]
Title: Legacy SSA

[V4 Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding
Style: TopMid, Arial, 24, 65535, 16777215, 0, 0, -1, 1, 1, 2, 1, 6, 10, 10, 10, 0, 1
Style: MidRight, Arial, 24, 255, 0, 0, 0, 0, 0, 4, 1, 0, 11, 10, 10, 10, 128, 1

[Events]
Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: Marked=0,0:00:01.00,0:00:02.00,TopMid,,0,0,0,Scroll up;100;500;20;50,Line1\\NLine2\\nSoft\\hNBSP
Dialogue: Marked=0,0:00:02.00,0:00:03.00,MidRight,,0,0,0,Scroll down;50;400;10,Down
";
        let doc = parse_ass(ssa).unwrap();
        assert!(doc.script_info.scaled_border_and_shadow); // default true
        assert_eq!(doc.styles.len(), 2);

        // SSA alignment 6 (top-center) -> ASS 8; decimal 65535 = 0x0000FFFF => R=255, G=255, B=0
        let s0 = &doc.styles[0];
        assert_eq!(s0.alignment, 8);
        assert_eq!(s0.primary_color, AssColor::rgba(255, 255, 0, 255));
        assert_eq!(s0.bold, 700);
        assert!(s0.italic);

        // SSA alignment 11 (mid-right) -> ASS 6; AlphaLevel=128 -> rgba_a=127; BorderStyle=4
        let s1 = &doc.styles[1];
        assert_eq!(s1.alignment, 6);
        assert_eq!(s1.primary_color, AssColor::rgba(255, 0, 0, 127));
        assert_eq!(s1.bold, 400);
        assert_eq!(s1.border_style, BorderStyle::OpaqueBoxNoShadow);

        let e0 = &doc.events[0];
        assert_eq!(
            e0.effect,
            EventEffect::ScrollUp {
                y1: 100.0,
                y2: 500.0,
                delay: 20.0,
                fadeaway_height: 50.0,
            }
        );
        assert_eq!(e0.spans[0].content, SpanContent::Text("Line1".into()));
        assert_eq!(e0.spans[1].content, SpanContent::HardBreak);
        assert_eq!(e0.spans[2].content, SpanContent::Text("Line2".into()));
        assert_eq!(e0.spans[3].content, SpanContent::SoftBreak);
        assert_eq!(
            e0.spans[4].content,
            SpanContent::Text("Soft\u{00A0}NBSP".into())
        );

        assert_eq!(
            doc.events[1].effect,
            EventEffect::ScrollDown {
                y1: 50.0,
                y2: 400.0,
                delay: 10.0,
                fadeaway_height: 0.0,
            }
        );
    }

    #[test]
    fn parses_tier1_to_4_override_tags_and_nested_transforms() {
        let ass = "\
[Events]
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an5\\pos(960,540)\\org(100,200)\\fad(300,400)\\q2\\clip(10,20,300,400)\\fnNoto Sans\\fs42\\b1\\i1\\u1\\s1\\c&H112233&\\2c&H445566&\\3c&H778899&\\4c&HAABBCC&\\alpha&H80&\\1a&H00&\\bord3\\xbord4\\ybord5\\shad2\\xshad-1\\yshad3\\blur2.5\\be4\\fscx120\\fscy80\\fsp1.5\\frz45\\frx10\\fry-15\\fax0.2\\fay-0.1\\t(0,1000,1.5,\\fs60\\clip(0,0,500,500))}Styled{\\rAlt\\b0}Reset
";
        let doc = parse_ass(ass).unwrap();
        let ev = &doc.events[0];

        assert_eq!(ev.alignment_override, Some(5));
        assert_eq!(ev.pos, Some((960.0, 540.0)));
        assert_eq!(ev.origin, Some((100.0, 200.0)));
        assert_eq!(
            ev.fade,
            Some(FadeEffect::Simple {
                fade_in_ms: 300,
                fade_out_ms: 400,
            })
        );
        assert_eq!(ev.wrap_style_override, Some(2));
        assert_eq!(
            ev.clip,
            Some(ClipSpec {
                inverse: false,
                shape: ClipShape::Rect {
                    x1: 10.0,
                    y1: 20.0,
                    x2: 300.0,
                    y2: 400.0,
                },
            })
        );

        let s0 = &ev.spans[0];
        assert_eq!(s0.content, SpanContent::Text("Styled".into()));
        assert!(s0.overrides.contains(&OverrideOp::FontName("Noto Sans".into())));
        assert!(s0.overrides.contains(&OverrideOp::FontSize(42.0)));
        assert!(s0.overrides.contains(&OverrideOp::Bold(700)));
        assert!(s0.overrides.contains(&OverrideOp::Italic(true)));
        assert!(s0.overrides.contains(&OverrideOp::Underline(true)));
        assert!(s0.overrides.contains(&OverrideOp::StrikeOut(true)));
        assert!(s0.overrides.contains(&OverrideOp::PrimaryColor([0x33, 0x22, 0x11])));
        assert!(s0.overrides.contains(&OverrideOp::SecondaryColor([0x66, 0x55, 0x44])));
        assert!(s0.overrides.contains(&OverrideOp::OutlineColor([0x99, 0x88, 0x77])));
        assert!(s0.overrides.contains(&OverrideOp::BackColor([0xCC, 0xBB, 0xAA])));
        assert!(s0.overrides.contains(&OverrideOp::AllAlpha(127)));
        assert!(s0.overrides.contains(&OverrideOp::PrimaryAlpha(255)));
        assert!(s0.overrides.contains(&OverrideOp::Border(3.0)));
        assert!(s0.overrides.contains(&OverrideOp::BorderX(4.0)));
        assert!(s0.overrides.contains(&OverrideOp::BorderY(5.0)));
        assert!(s0.overrides.contains(&OverrideOp::Shadow(2.0)));
        assert!(s0.overrides.contains(&OverrideOp::ShadowX(-1.0)));
        assert!(s0.overrides.contains(&OverrideOp::ShadowY(3.0)));
        assert!(s0.overrides.contains(&OverrideOp::Blur(2.5)));
        assert!(s0.overrides.contains(&OverrideOp::BlurEdges(4)));
        assert!(s0.overrides.contains(&OverrideOp::ScaleX(120.0)));
        assert!(s0.overrides.contains(&OverrideOp::ScaleY(80.0)));
        assert!(s0.overrides.contains(&OverrideOp::Spacing(1.5)));
        assert!(s0.overrides.contains(&OverrideOp::RotateZ(45.0)));
        assert!(s0.overrides.contains(&OverrideOp::RotateX(10.0)));
        assert!(s0.overrides.contains(&OverrideOp::RotateY(-15.0)));
        assert!(s0.overrides.contains(&OverrideOp::ShearX(0.2)));
        assert!(s0.overrides.contains(&OverrideOp::ShearY(-0.1)));

        // Nested `\clip(...)` inside `\t(...)` parsed properly!
        assert_eq!(s0.transforms.len(), 1);
        let tr = &s0.transforms[0];
        assert_eq!(tr.t1_ms, Some(0));
        assert_eq!(tr.t2_ms, Some(1000));
        assert!((tr.accel - 1.5).abs() < 1e-4);
        assert_eq!(
            tr.ops,
            vec![
                OverrideOp::FontSize(60.0),
                OverrideOp::Clip(ClipSpec {
                    inverse: false,
                    shape: ClipShape::Rect {
                        x1: 0.0,
                        y1: 0.0,
                        x2: 500.0,
                        y2: 500.0,
                    },
                }),
            ]
        );

        // Reset span clears prior overrides and transforms
        let s1 = &ev.spans[1];
        assert_eq!(s1.content, SpanContent::Text("Reset".into()));
        assert_eq!(
            s1.overrides,
            vec![OverrideOp::Reset(Some("Alt".into())), OverrideOp::Bold(400)]
        );
        assert!(s1.transforms.is_empty());
    }

    #[test]
    fn parses_move_complex_fade_vector_iclip_and_karaoke() {
        let ass = "\
[Events]
Dialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,{\\move(10,20,300,400,500,2500)\\fade(255,0,255,0,500,4500,5000)\\iclip(2,m 0 0 l 100 0 100 100)}{\\k50}Hel{\\kf100}lo{\\kt300\\ko25}World{\\K40}!
";
        let doc = parse_ass(ass).unwrap();
        let ev = &doc.events[0];

        assert_eq!(
            ev.move_effect,
            Some(MoveEffect {
                x1: 10.0,
                y1: 20.0,
                x2: 300.0,
                y2: 400.0,
                t1: Some(500),
                t2: Some(2500),
            })
        );
        assert_eq!(
            ev.fade,
            Some(FadeEffect::Complex {
                a1: 255,
                a2: 0,
                a3: 255,
                t1: 0,
                t2: 500,
                t3: 4500,
                t4: 5000,
            })
        );
        assert_eq!(
            ev.clip,
            Some(ClipSpec {
                inverse: true,
                shape: ClipShape::Vector {
                    scale: 2,
                    commands: vec![
                        DrawingCommand::MoveTo(0.0, 0.0),
                        DrawingCommand::LineTo(100.0, 0.0),
                        DrawingCommand::LineTo(100.0, 100.0),
                    ],
                },
            })
        );

        assert_eq!(ev.spans.len(), 4);
        assert_eq!(
            ev.spans[0].karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Instant,
                start_offset_ms: 0,
                duration_ms: 500,
            })
        );
        assert_eq!(
            ev.spans[1].karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Fill,
                start_offset_ms: 500,
                duration_ms: 1000,
            })
        );
        // `\kt300` jumped cursor to 3000ms
        assert_eq!(
            ev.spans[2].karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Outline,
                start_offset_ms: 3000,
                duration_ms: 250,
            })
        );
        assert_eq!(
            ev.spans[3].karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Fill,
                start_offset_ms: 3250,
                duration_ms: 400,
            })
        );
    }

    #[test]
    fn parses_drawing_mode_and_all_drawing_commands() {
        let cmds = parse_ass_drawing(
            "m 0 0 n 5 5 l 10 20 30 40 b 1 2 3 4 5 6 7 8 9 10 11 12 s 100 100 110 120 130 140 p 150 160 c",
        );
        assert_eq!(
            cmds,
            vec![
                DrawingCommand::MoveTo(0.0, 0.0),
                DrawingCommand::MoveNoClose(5.0, 5.0),
                DrawingCommand::LineTo(10.0, 20.0),
                DrawingCommand::LineTo(30.0, 40.0),
                DrawingCommand::CubicTo(1.0, 2.0, 3.0, 4.0, 5.0, 6.0),
                DrawingCommand::CubicTo(7.0, 8.0, 9.0, 10.0, 11.0, 12.0),
                DrawingCommand::SplineStart(100.0, 100.0),
                DrawingCommand::SplinePoint(110.0, 120.0),
                DrawingCommand::SplinePoint(130.0, 140.0),
                DrawingCommand::SplinePoint(150.0, 160.0),
                DrawingCommand::SplineClose,
            ]
        );

        let ass = "[Events]\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\p2\\pbo-10}m 0 0 l 20 0 20 20{\\p0}After\n";
        let doc = parse_ass(ass).unwrap();
        let spans = &doc.events[0].spans;
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0].content,
            SpanContent::Drawing {
                scale: 2,
                commands: vec![
                    DrawingCommand::MoveTo(0.0, 0.0),
                    DrawingCommand::LineTo(20.0, 0.0),
                    DrawingCommand::LineTo(20.0, 20.0),
                ],
            }
        );
        assert!(spans[0]
            .overrides
            .contains(&OverrideOp::DrawingBaselineOffset(-10.0)));
        assert_eq!(spans[1].content, SpanContent::Text("After".into()));
    }

    #[test]
    fn decodes_embedded_uuencoded_fonts_with_tail_padding() {
        let payload1: Vec<u8> = b"OTTO\x00\x01\x02\x03\x04\x05\xFF\xFE\x7F".to_vec(); // len 13 (rem 1 -> 2-char tail)
        let payload2: Vec<u8> = b"\x00\x01\x00\x00\xAB\xCD\xEF\x12".to_vec(); // len 8 (rem 2 -> 3-char tail)
        let enc1 = uuencode_ass(&payload1);
        let enc2 = uuencode_ass(&payload2);

        let ass = format!(
            "[Fonts]\nfontname: Custom_0.otf\n{}\nfontname: Test_1.ttf\n{}\n",
            enc1, enc2
        );
        let doc = parse_ass(&ass).unwrap();
        assert_eq!(doc.embedded_fonts.len(), 2);
        assert_eq!(doc.embedded_fonts[0].name, "Custom_0.otf");
        assert_eq!(doc.embedded_fonts[0].data, payload1);
        assert_eq!(doc.embedded_fonts[1].name, "Test_1.ttf");
        assert_eq!(doc.embedded_fonts[1].data, payload2);
    }

    #[test]
    fn fails_open_on_comments_unknown_tags_and_unclosed_braces() {
        let ass = "[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{pure comment}Hello {comment\\unknown123\\b1}Bold {unclosed\n";
        let doc = parse_ass(ass).unwrap();
        let spans = &doc.events[0].spans;
        assert_eq!(spans[0].content, SpanContent::Text("Hello ".into()));
        assert!(spans[0].overrides.is_empty());
        assert_eq!(spans[1].content, SpanContent::Text("Bold {unclosed".into()));
        assert_eq!(spans[1].overrides, vec![OverrideOp::Bold(700)]);
    }

    #[test]
    fn parses_all_ssa_alignments_and_bare_tag_resets_and_transform_variants() {
        // Test every SSA alignment 1,2,3 / 5,6,7 / 9,10,11 -> ASS 1,2,3 / 7,8,9 / 4,5,6
        let pairs = [
            (1, 1),
            (2, 2),
            (3, 3),
            (5, 7),
            (6, 8),
            (7, 9),
            (9, 4),
            (10, 5),
            (11, 6),
        ];
        for (ssa, expected) in pairs {
            let ass = format!(
                "[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{{\\a{ssa}}}Hi\n"
            );
            let doc = parse_ass(&ass).unwrap();
            assert_eq!(doc.events[0].alignment_override, Some(expected));
        }

        // Bare `\c` and `\b` reset their individual overrides; `\t` supports 0/1/2/3 numeric args
        let ass = "[Events]\nDialogue: 0,0:00:00.00,0:00:04.00,Default,,0,0,0,,{\\c&H0000FF&\\b1}RedBold{\\c\\b}Plain{\\t(\\fr360)\\t(2.0,\\fscx150)\\t(100,500,\\blur3)}Anim\n";
        let doc = parse_ass(ass).unwrap();
        let spans = &doc.events[0].spans;
        assert_eq!(spans[0].content, SpanContent::Text("RedBold".into()));
        assert!(spans[0].overrides.contains(&OverrideOp::PrimaryColor([255, 0, 0])));
        assert!(spans[0].overrides.contains(&OverrideOp::Bold(700)));

        assert_eq!(spans[1].content, SpanContent::Text("Plain".into()));
        assert!(spans[1].overrides.is_empty());

        assert_eq!(spans[2].content, SpanContent::Text("Anim".into()));
        assert_eq!(spans[2].transforms.len(), 3);
        assert_eq!(spans[2].transforms[0].t1_ms, None);
        assert_eq!(spans[2].transforms[0].accel, 1.0);
        assert_eq!(spans[2].transforms[0].ops, vec![OverrideOp::RotateZ(360.0)]);
        assert_eq!(spans[2].transforms[1].t1_ms, None);
        assert_eq!(spans[2].transforms[1].accel, 2.0);
        assert_eq!(spans[2].transforms[1].ops, vec![OverrideOp::ScaleX(150.0)]);
        assert_eq!(spans[2].transforms[2].t1_ms, Some(100));
        assert_eq!(spans[2].transforms[2].t2_ms, Some(500));
        assert_eq!(spans[2].transforms[2].accel, 1.0);
        assert_eq!(spans[2].transforms[2].ops, vec![OverrideOp::Blur(3.0)]);
    }

    #[test]
    fn parses_glued_drawing_coords_and_ignores_truncated_tail() {
        let cmds = parse_ass_drawing("m0 0 l10-20 30.5 40.25 99");
        assert_eq!(
            cmds,
            vec![
                DrawingCommand::MoveTo(0.0, 0.0),
                DrawingCommand::LineTo(10.0, -20.0),
                DrawingCommand::LineTo(30.5, 40.25),
            ]
        );
    }

    #[test]
    fn handles_many_unclosed_braces_in_linear_time() {
        let tail = "{".repeat(30_000);
        let ass = format!(
            "[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{{\\b1}}ok{tail}\n"
        );
        let doc = parse_ass(&ass).unwrap();
        assert_eq!(doc.events.len(), 1);
        assert_eq!(doc.events[0].spans.len(), 1);
        assert_eq!(
            doc.events[0].spans[0].content,
            SpanContent::Text(format!("ok{tail}"))
        );
        assert!(doc.events[0].spans[0]
            .overrides
            .contains(&OverrideOp::Bold(700)));
    }
}
