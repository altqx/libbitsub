//! Zero-dependency SubRip (`.srt`) parser.
//!
//! Fail-open implementation modeled after FFmpeg's `srtdec.c` and `htmlsubtitles.c`:
//! - Optional UTF-8 BOM stripping and CRLF/CR/LF normalization.
//! - Tolerant cue block parsing (missing or non-monotonic sequence numbers, `,` or `.`
//!   millisecond separators, 1..=3 millisecond digits, optional trailing SubRip
//!   `X1:.. X2:.. Y1:.. Y2:..` coordinates).
//! - Non-nested binary HTML toggles (`<b>`, `<i>`, `<u>`, `<s>`), stack-based `<font>`
//!   (max depth 16, `color`/`face`/`size`), `<br>` breaks, ASS `{\an1}`..`{\an9}`
//!   alignment tags, and legacy MicroDVD `{b}`/`{i}`/`{u}`/`{s}`/`{Y:...}`/`{y:...}`.
//! - Preserves literal `<<` and fails open on broken or unrecognized tags without
//!   dropping dialogue text.

use std::borrow::Cow;

use crate::encode::EncodeError;
use crate::text::ir::{
    EventEffect, OverrideOp, ParsedTextDocument, ScriptInfo, SpanContent, StyledSpan, TextFormat,
    TextStyle, TimedTextEvent,
};

const MAX_FONT_STACK_DEPTH: usize = 16;

/// Parse a SubRip (`.srt`) subtitle document into the shared text IR.
pub fn parse_srt(input: &str) -> Result<ParsedTextDocument, EncodeError> {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = normalize_newlines(stripped);
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut events = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        if lines[i].trim().is_empty() {
            i += 1;
            continue;
        }

        let timing = if let Some(t) = parse_srt_timing_line(lines[i]) {
            i += 1;
            t
        } else if i + 1 < lines.len() {
            if let Some(t) = parse_srt_timing_line(lines[i + 1]) {
                i += 2;
                t
            } else {
                i += 1;
                continue;
            }
        } else {
            break;
        };

        let mut payload_lines = Vec::new();
        while i < lines.len() {
            let line = lines[i];
            if line.trim().is_empty() {
                i += 1;
                break;
            }
            if is_next_cue_start(&lines, i) {
                break;
            }
            payload_lines.push(line);
            i += 1;
        }

        let (start_ms, end_ms) = timing;
        if end_ms < start_ms || payload_lines.is_empty() {
            continue;
        }

        let (alignment_override, spans) = parse_srt_payload(&payload_lines);
        if spans.is_empty() {
            continue;
        }

        events.push(TimedTextEvent {
            layer: 0,
            start_ms,
            end_ms,
            style_name: "Default".to_string(),
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
            effect: EventEffect::None,
            alignment_override,
            pos: None,
            move_effect: None,
            origin: None,
            fade: None,
            clip: None,
            wrap_style_override: None,
            spans,
            forced: false,
            vtt_box: None,
        });
    }

    Ok(ParsedTextDocument {
        format: TextFormat::Srt,
        script_info: ScriptInfo::default(),
        styles: vec![TextStyle::default()],
        events,
        embedded_fonts: Vec::new(),
    })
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

fn is_next_cue_start(lines: &[&str], idx: usize) -> bool {
    if parse_srt_timing_line(lines[idx]).is_some() {
        return true;
    }
    let trimmed = lines[idx].trim();
    if !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && idx + 1 < lines.len()
        && parse_srt_timing_line(lines[idx + 1]).is_some()
    {
        return true;
    }
    false
}

fn parse_srt_timing_line(line: &str) -> Option<(u32, u32)> {
    let arrow = line.find("-->")?;
    let left = line[..arrow].trim();
    let right_full = line[arrow + 3..].trim();
    if left.is_empty() || right_full.is_empty() {
        return None;
    }

    // End timestamp is the first whitespace-delimited token; optional trailing
    // SubRip positioning coordinates (`X1:.. X2:.. Y1:.. Y2:..`) follow it.
    let end_token = right_full.split_whitespace().next()?;
    let start_ms = parse_srt_timestamp(left)?;
    let end_ms = parse_srt_timestamp(end_token)?;
    Some((start_ms, end_ms))
}

fn parse_srt_timestamp(s: &str) -> Option<u32> {
    let s = s.trim();
    let (hms, ms) = if let Some(sep_pos) = s.rfind([',', '.']) {
        let frac = &s[sep_pos + 1..];
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ms = parse_millis_digits(frac)?;
        (&s[..sep_pos], ms)
    } else {
        (s, 0u32)
    };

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

fn parse_millis_digits(frac: &str) -> Option<u32> {
    let bytes = frac.as_bytes();
    match bytes.len() {
        0 => None,
        1 => Some((bytes[0] - b'0') as u32 * 100),
        2 => Some(((bytes[0] - b'0') as u32 * 10 + (bytes[1] - b'0') as u32) * 10),
        _ => Some(
            (bytes[0] - b'0') as u32 * 100
                + (bytes[1] - b'0') as u32 * 10
                + (bytes[2] - b'0') as u32,
        ),
    }
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[derive(Debug, Clone, Default)]
struct FontFrame {
    color: Option<[u8; 3]>,
    face: Option<String>,
    size: Option<f32>,
}

#[derive(Debug, Default)]
struct SrtStyleState {
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    line_bold: bool,
    line_italic: bool,
    line_underline: bool,
    line_strikeout: bool,
    font_stack: Vec<FontFrame>,
    font_overflow: usize,
}

impl SrtStyleState {
    fn clear_line_flags(&mut self) {
        self.line_bold = false;
        self.line_italic = false;
        self.line_underline = false;
        self.line_strikeout = false;
    }

    fn push_font(&mut self, frame: FontFrame) {
        if self.font_stack.len() < MAX_FONT_STACK_DEPTH {
            self.font_stack.push(frame);
        } else {
            self.font_overflow += 1;
        }
    }

    fn pop_font(&mut self) {
        if self.font_overflow > 0 {
            self.font_overflow -= 1;
        } else {
            self.font_stack.pop();
        }
    }

    fn to_overrides(&self) -> Vec<OverrideOp> {
        let mut ops = Vec::new();
        if self.bold || self.line_bold {
            ops.push(OverrideOp::Bold(700));
        }
        if self.italic || self.line_italic {
            ops.push(OverrideOp::Italic(true));
        }
        if self.underline || self.line_underline {
            ops.push(OverrideOp::Underline(true));
        }
        if self.strikeout || self.line_strikeout {
            ops.push(OverrideOp::StrikeOut(true));
        }
        if let Some(color) = self.font_stack.iter().rev().find_map(|f| f.color) {
            ops.push(OverrideOp::PrimaryColor(color));
        }
        if let Some(face) = self.font_stack.iter().rev().find_map(|f| f.face.as_ref()) {
            ops.push(OverrideOp::FontName(face.clone()));
        }
        if let Some(size) = self.font_stack.iter().rev().find_map(|f| f.size) {
            ops.push(OverrideOp::FontSize(size));
        }
        ops
    }
}

fn parse_srt_payload(lines: &[&str]) -> (Option<u8>, Vec<StyledSpan>) {
    let mut state = SrtStyleState::default();
    let mut spans = Vec::new();
    let mut alignment_override: Option<u8> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if line_idx > 0 {
            state.clear_line_flags();
            spans.push(StyledSpan {
                content: SpanContent::HardBreak,
                overrides: Vec::new(),
                transforms: Vec::new(),
                karaoke: None,
                reveal_offset_ms: None,
            });
        }

        let mut text_buf = String::new();
        let bytes = line.as_bytes();
        let mut pos = 0;
        let mut no_more_gt = false;
        let mut next_close_brace: Option<usize> = None;
        let mut no_more_close_brace = false;

        while pos < bytes.len() {
            match bytes[pos] {
                b'<' => {
                    if pos + 1 < bytes.len() && bytes[pos + 1] == b'<' {
                        text_buf.push_str("<<");
                        pos += 2;
                        continue;
                    }

                    if !no_more_gt {
                        if let Some((tag_end, action)) = parse_html_tag(line, pos, &mut no_more_gt)
                        {
                            flush_text(&mut text_buf, &state, &mut spans);
                            match action {
                                HtmlTagAction::Bold(v) => state.bold = v,
                                HtmlTagAction::Italic(v) => state.italic = v,
                                HtmlTagAction::Underline(v) => state.underline = v,
                                HtmlTagAction::StrikeOut(v) => state.strikeout = v,
                                HtmlTagAction::FontOpen(frame) => state.push_font(frame),
                                HtmlTagAction::FontClose => state.pop_font(),
                                HtmlTagAction::LineBreak => {
                                    spans.push(StyledSpan {
                                        content: SpanContent::HardBreak,
                                        overrides: Vec::new(),
                                        transforms: Vec::new(),
                                        karaoke: None,
                                        reveal_offset_ms: None,
                                    });
                                }
                            }
                            pos = tag_end;
                            continue;
                        }
                    }
                    text_buf.push('<');
                    pos += 1;
                }
                b'{' => {
                    if !no_more_close_brace {
                        let close_abs = match next_close_brace {
                            Some(idx) if idx > pos => Some(idx),
                            _ => {
                                let found = line[pos + 1..].find('}').map(|rel| pos + 1 + rel);
                                next_close_brace = found;
                                if found.is_none() {
                                    no_more_close_brace = true;
                                }
                                found
                            }
                        };
                        if let Some(close_abs) = close_abs {
                            if let Some((brace_end, brace_action)) =
                                parse_brace_tag(line, pos, close_abs)
                            {
                                flush_text(&mut text_buf, &state, &mut spans);
                                apply_brace_action(
                                    brace_action,
                                    &mut state,
                                    &mut alignment_override,
                                );
                                pos = brace_end;
                                continue;
                            }
                        }
                    }
                    text_buf.push('{');
                    pos += 1;
                }
                _ => {
                    let ch = line[pos..].chars().next().unwrap();
                    text_buf.push(ch);
                    pos += ch.len_utf8();
                }
            }
        }

        flush_text(&mut text_buf, &state, &mut spans);
    }

    (alignment_override, spans)
}

fn flush_text(buf: &mut String, state: &SrtStyleState, spans: &mut Vec<StyledSpan>) {
    if buf.is_empty() {
        return;
    }
    let text = std::mem::take(buf);
    spans.push(StyledSpan {
        content: SpanContent::Text(text),
        overrides: state.to_overrides(),
        transforms: Vec::new(),
        karaoke: None,
        reveal_offset_ms: None,
    });
}

enum HtmlTagAction {
    Bold(bool),
    Italic(bool),
    Underline(bool),
    StrikeOut(bool),
    FontOpen(FontFrame),
    FontClose,
    LineBreak,
}

fn parse_html_tag(
    line: &str,
    start: usize,
    no_more_gt: &mut bool,
) -> Option<(usize, HtmlTagAction)> {
    let rest = &line[start + 1..];
    let mut quote: Option<u8> = None;
    let mut close_rel = None;
    let mut saw_gt = false;
    for (idx, b) in rest.bytes().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                } else if b == b'>' {
                    saw_gt = true;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => {
                    close_rel = Some(idx);
                    break;
                }
                b'<' => return None,
                _ => {}
            },
        }
    }
    let Some(close_rel) = close_rel else {
        if !saw_gt {
            *no_more_gt = true;
        }
        return None;
    };
    let inner = rest[..close_rel].trim();
    if inner.is_empty() {
        return None;
    }

    let end_pos = start + 1 + close_rel + 1;

    let (closing, body) = if let Some(stripped) = inner.strip_prefix('/') {
        (true, stripped.trim())
    } else {
        (false, inner)
    };

    let name_len = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if name_len == 0 {
        return None;
    }
    let name = &body[..name_len];
    let after_name = body[name_len..].trim();

    if name.eq_ignore_ascii_case("b") && after_name.is_empty() {
        return Some((end_pos, HtmlTagAction::Bold(!closing)));
    }
    if name.eq_ignore_ascii_case("i") && after_name.is_empty() {
        return Some((end_pos, HtmlTagAction::Italic(!closing)));
    }
    if name.eq_ignore_ascii_case("u") && after_name.is_empty() {
        return Some((end_pos, HtmlTagAction::Underline(!closing)));
    }
    if name.eq_ignore_ascii_case("s") && after_name.is_empty() {
        return Some((end_pos, HtmlTagAction::StrikeOut(!closing)));
    }
    if name.eq_ignore_ascii_case("br") && !closing && (after_name.is_empty() || after_name == "/") {
        return Some((end_pos, HtmlTagAction::LineBreak));
    }
    if name.eq_ignore_ascii_case("font") {
        if closing {
            if after_name.is_empty() {
                return Some((end_pos, HtmlTagAction::FontClose));
            }
            return None;
        }
        let frame = parse_font_attributes(after_name);
        return Some((end_pos, HtmlTagAction::FontOpen(frame)));
    }

    None
}

fn parse_font_attributes(attrs: &str) -> FontFrame {
    let mut frame = FontFrame::default();
    let bytes = attrs.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let key_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        if i == key_start {
            if let Some(ch) = attrs[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        let key = &attrs[key_start..i];

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let v = &attrs[val_start..i];
            if i < bytes.len() && bytes[i] == q {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs[val_start..i]
        };

        let val = val.trim();
        if val.is_empty() {
            continue;
        }

        if key.eq_ignore_ascii_case("color") {
            if let Some(rgb) = parse_html_color(val) {
                frame.color = Some(rgb);
            }
        } else if key.eq_ignore_ascii_case("face") {
            frame.face = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("size") {
            let cleaned = val
                .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%')
                .trim();
            if let Ok(sz) = cleaned.parse::<f32>() {
                if sz.is_finite() && sz > 0.0 {
                    frame.size = Some(sz);
                }
            }
        }
    }

    frame
}

enum BraceAction {
    AssBlock { alignment: Option<u8> },
    ToggleBold(bool),
    ToggleItalic(bool),
    ToggleUnderline(bool),
    ToggleStrikeOut(bool),
    MicroDvdFlags { per_line: bool, flags: String },
}

fn parse_brace_tag(line: &str, start: usize, close_abs: usize) -> Option<(usize, BraceAction)> {
    let inner = &line[start + 1..close_abs];
    let end_pos = close_abs + 1;

    if inner.starts_with('\\') {
        let alignment = extract_ass_alignment_from_block(inner);
        return Some((end_pos, BraceAction::AssBlock { alignment }));
    }

    let trimmed = inner.trim();
    if trimmed.eq_ignore_ascii_case("b") {
        return Some((end_pos, BraceAction::ToggleBold(true)));
    }
    if trimmed.eq_ignore_ascii_case("/b") {
        return Some((end_pos, BraceAction::ToggleBold(false)));
    }
    if trimmed.eq_ignore_ascii_case("i") {
        return Some((end_pos, BraceAction::ToggleItalic(true)));
    }
    if trimmed.eq_ignore_ascii_case("/i") {
        return Some((end_pos, BraceAction::ToggleItalic(false)));
    }
    if trimmed.eq_ignore_ascii_case("u") {
        return Some((end_pos, BraceAction::ToggleUnderline(true)));
    }
    if trimmed.eq_ignore_ascii_case("/u") {
        return Some((end_pos, BraceAction::ToggleUnderline(false)));
    }
    if trimmed.eq_ignore_ascii_case("s") {
        return Some((end_pos, BraceAction::ToggleStrikeOut(true)));
    }
    if trimmed.eq_ignore_ascii_case("/s") {
        return Some((end_pos, BraceAction::ToggleStrikeOut(false)));
    }

    if let Some(flags) = trimmed.strip_prefix("Y:") {
        return Some((
            end_pos,
            BraceAction::MicroDvdFlags {
                per_line: false,
                flags: flags.to_string(),
            },
        ));
    }
    if let Some(flags) = trimmed.strip_prefix("y:") {
        return Some((
            end_pos,
            BraceAction::MicroDvdFlags {
                per_line: true,
                flags: flags.to_string(),
            },
        ));
    }

    None
}

fn extract_ass_alignment_from_block(inner: &str) -> Option<u8> {
    for part in inner.split('\\').skip(1) {
        if part
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"an"))
        {
            let rest = &part[2..];
            let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if let Ok(n) = rest[..digits_len].parse::<u8>() {
                if (1..=9).contains(&n) {
                    return Some(n);
                }
            }
        } else if part.starts_with(['a', 'A']) {
            let rest = &part[1..];
            if !rest
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"lpha"))
            {
                let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if let Ok(ssa) = rest[..digits_len].parse::<u8>() {
                    if let Some(numpad) = ssa_to_ass_alignment(ssa) {
                        return Some(numpad);
                    }
                }
            }
        }
    }
    None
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

fn apply_brace_action(
    action: BraceAction,
    state: &mut SrtStyleState,
    alignment_override: &mut Option<u8>,
) {
    match action {
        BraceAction::AssBlock { alignment } => {
            if alignment_override.is_none() {
                *alignment_override = alignment;
            }
        }
        BraceAction::ToggleBold(v) => state.bold = v,
        BraceAction::ToggleItalic(v) => state.italic = v,
        BraceAction::ToggleUnderline(v) => state.underline = v,
        BraceAction::ToggleStrikeOut(v) => state.strikeout = v,
        BraceAction::MicroDvdFlags { per_line, flags } => {
            for ch in flags.chars() {
                match ch.to_ascii_lowercase() {
                    'b' => {
                        if per_line {
                            state.line_bold = true;
                        } else {
                            state.bold = true;
                        }
                    }
                    'i' => {
                        if per_line {
                            state.line_italic = true;
                        } else {
                            state.italic = true;
                        }
                    }
                    'u' => {
                        if per_line {
                            state.line_underline = true;
                        } else {
                            state.underline = true;
                        }
                    }
                    's' => {
                        if per_line {
                            state.line_strikeout = true;
                        } else {
                            state.strikeout = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn parse_html_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        return parse_hex_rgb(hex);
    }
    if s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return parse_hex_rgb(s);
    }
    lookup_named_color(s)
}

fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some([r * 17, g * 17, b * 17])
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some([r, g, b])
        }
        _ => None,
    }
}

fn lookup_named_color(name: &str) -> Option<[u8; 3]> {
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
    fn parses_basic_srt_with_bom_and_crlf() {
        let srt = "\u{FEFF}1\r\n00:00:01,500 --> 00:00:04,250\r\nHello world\r\nSecond line\r\n\r\n2\r\n00:00:05.5 --> 00:00:07.05\r\nThird line\r";
        let doc = parse_srt(srt).unwrap();
        assert_eq!(doc.format, TextFormat::Srt);
        assert_eq!(doc.events.len(), 2);

        let e0 = &doc.events[0];
        assert_eq!(e0.start_ms, 1500);
        assert_eq!(e0.end_ms, 4250);
        assert_eq!(e0.spans.len(), 3);
        assert_eq!(e0.spans[0].content, SpanContent::Text("Hello world".into()));
        assert_eq!(e0.spans[1].content, SpanContent::HardBreak);
        assert_eq!(e0.spans[2].content, SpanContent::Text("Second line".into()));

        let e1 = &doc.events[1];
        assert_eq!(e1.start_ms, 5500);
        assert_eq!(e1.end_ms, 7050);
        assert_eq!(e1.spans[0].content, SpanContent::Text("Third line".into()));
    }

    #[test]
    fn tolerates_missing_and_non_monotonic_sequence_numbers_and_coords() {
        let srt = "\
00:00:01,000 --> 00:00:02,000 X1:100 X2:600 Y1:50 Y2:120
No index line

99
00:00:03,000 --> 00:00:04,000
High index

2
00:00:05,000 --> 00:00:06,000
Lower index
";
        let doc = parse_srt(srt).unwrap();
        assert_eq!(doc.events.len(), 3);
        assert_eq!(doc.events[0].start_ms, 1000);
        assert_eq!(doc.events[0].end_ms, 2000);
        assert_eq!(doc.events[1].start_ms, 3000);
        assert_eq!(doc.events[2].start_ms, 5000);
    }

    #[test]
    fn parses_binary_html_toggles_including_misnested() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\n<B>foo <I>bar</b> baz</i> <u>under</u> <s>strike</s>\n";
        let doc = parse_srt(srt).unwrap();
        let spans = &doc.events[0].spans;

        assert_eq!(spans[0].content, SpanContent::Text("foo ".into()));
        assert_eq!(spans[0].overrides, vec![OverrideOp::Bold(700)]);

        assert_eq!(spans[1].content, SpanContent::Text("bar".into()));
        assert_eq!(
            spans[1].overrides,
            vec![OverrideOp::Bold(700), OverrideOp::Italic(true)]
        );

        assert_eq!(spans[2].content, SpanContent::Text(" baz".into()));
        assert_eq!(spans[2].overrides, vec![OverrideOp::Italic(true)]);

        assert_eq!(spans[3].content, SpanContent::Text(" ".into()));
        assert!(spans[3].overrides.is_empty());

        assert_eq!(spans[4].content, SpanContent::Text("under".into()));
        assert_eq!(spans[4].overrides, vec![OverrideOp::Underline(true)]);

        assert_eq!(spans[6].content, SpanContent::Text("strike".into()));
        assert_eq!(spans[6].overrides, vec![OverrideOp::StrikeOut(true)]);
    }

    #[test]
    fn parses_font_stack_colors_faces_sizes_and_depth_limit() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<font color=\"#f0a\" face='Roboto' size=32>A<font color=00ff00>B</font>C<font color=\"yellow\">D</font></font>E\n";
        let doc = parse_srt(srt).unwrap();
        let spans = &doc.events[0].spans;

        assert_eq!(spans[0].content, SpanContent::Text("A".into()));
        assert_eq!(
            spans[0].overrides,
            vec![
                OverrideOp::PrimaryColor([255, 0, 170]),
                OverrideOp::FontName("Roboto".into()),
                OverrideOp::FontSize(32.0),
            ]
        );

        assert_eq!(spans[1].content, SpanContent::Text("B".into()));
        assert_eq!(
            spans[1].overrides,
            vec![
                OverrideOp::PrimaryColor([0, 255, 0]),
                OverrideOp::FontName("Roboto".into()),
                OverrideOp::FontSize(32.0),
            ]
        );

        assert_eq!(spans[2].content, SpanContent::Text("C".into()));
        assert_eq!(
            spans[2].overrides,
            vec![
                OverrideOp::PrimaryColor([255, 0, 170]),
                OverrideOp::FontName("Roboto".into()),
                OverrideOp::FontSize(32.0),
            ]
        );

        assert_eq!(spans[3].content, SpanContent::Text("D".into()));
        assert!(
            spans[3]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 255, 0]))
        );

        assert_eq!(spans[4].content, SpanContent::Text("E".into()));
        assert!(spans[4].overrides.is_empty());

        let mut deep = String::from("1\n00:00:01,000 --> 00:00:02,000\n");
        for _ in 0..20 {
            deep.push_str("<font color=\"red\">");
        }
        deep.push_str("deep");
        for _ in 0..20 {
            deep.push_str("</font>");
        }
        deep.push_str("plain");
        let deep_doc = parse_srt(&deep).unwrap();
        assert_eq!(
            deep_doc.events[0].spans[0].content,
            SpanContent::Text("deep".into())
        );
        assert_eq!(
            deep_doc.events[0].spans[1].content,
            SpanContent::Text("plain".into())
        );
        assert!(deep_doc.events[0].spans[1].overrides.is_empty());
    }

    #[test]
    fn parses_ass_alignment_and_microdvd_brace_tags() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n{\\an8}{y:i}Line1\n{Y:b}{u}Line2{/u}\n";
        let doc = parse_srt(srt).unwrap();
        let ev = &doc.events[0];
        assert_eq!(ev.alignment_override, Some(8));
        assert_eq!(ev.spans[0].content, SpanContent::Text("Line1".into()));
        assert_eq!(ev.spans[0].overrides, vec![OverrideOp::Italic(true)]);
        assert_eq!(ev.spans[1].content, SpanContent::HardBreak);
        assert_eq!(ev.spans[2].content, SpanContent::Text("Line2".into()));
        assert_eq!(
            ev.spans[2].overrides,
            vec![OverrideOp::Bold(700), OverrideOp::Underline(true)]
        );
    }

    #[test]
    fn preserves_literal_double_lt_and_fails_open_on_broken_tags() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<<Hello>> 1 < 2 > 0 <unknown>text</unknown> <font color=\"red\n";
        let doc = parse_srt(srt).unwrap();
        let combined: String = doc.events[0]
            .spans
            .iter()
            .filter_map(|s| match &s.content {
                SpanContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            combined,
            "<<Hello>> 1 < 2 > 0 <unknown>text</unknown> <font color=\"red"
        );
    }

    #[test]
    fn skips_malformed_blocks_without_aborting_file() {
        let srt = "garbage\nnot a cue\n\n1\n00:00:05,000 --> 00:00:02,000\nReversed timing\n\n2\n00:00:06,000 --> 00:00:08,000\nValid cue\n";
        let doc = parse_srt(srt).unwrap();
        assert_eq!(doc.events.len(), 1);
        assert_eq!(
            doc.events[0].spans[0].content,
            SpanContent::Text("Valid cue".into())
        );
    }

    #[test]
    fn handles_adjacent_cues_without_blank_line_br_tags_and_guillemets_with_bold() {
        let srt = "\
1
00:00:01,000 --> 00:00:02,000
<<<b>Guillemet bold</b>>><br/>Next line
2
00:00:02,500 --> 00:00:03,500
{laughs} {s}struck{/s}
";
        let doc = parse_srt(srt).unwrap();
        assert_eq!(doc.events.len(), 2);

        let s0 = &doc.events[0].spans;
        assert_eq!(s0[0].content, SpanContent::Text("<<".into()));
        assert!(s0[0].overrides.is_empty());
        assert_eq!(s0[1].content, SpanContent::Text("Guillemet bold".into()));
        assert_eq!(s0[1].overrides, vec![OverrideOp::Bold(700)]);
        assert_eq!(s0[2].content, SpanContent::Text(">>".into()));
        assert_eq!(s0[3].content, SpanContent::HardBreak);
        assert_eq!(s0[4].content, SpanContent::Text("Next line".into()));

        let s1 = &doc.events[1].spans;
        assert_eq!(s1[0].content, SpanContent::Text("{laughs} ".into()));
        assert!(s1[0].overrides.is_empty());
        assert_eq!(s1[1].content, SpanContent::Text("struck".into()));
        assert_eq!(s1[1].overrides, vec![OverrideOp::StrikeOut(true)]);
    }

    #[test]
    fn handles_empty_and_whitespace_only_input() {
        assert!(parse_srt("").unwrap().events.is_empty());
        assert!(parse_srt("   \r\n\n\t  ").unwrap().events.is_empty());
    }

    #[test]
    fn handles_many_unclosed_tags_in_linear_time() {
        let braces = "{".repeat(30_000);
        let srt = format!("1\n00:00:01,000 --> 00:00:02,000\n<b>hi</b>{braces}\n");
        let doc = parse_srt(&srt).unwrap();
        assert_eq!(doc.events.len(), 1);
        let combined: String = doc.events[0]
            .spans
            .iter()
            .filter_map(|s| match &s.content {
                SpanContent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(combined, format!("hi{braces}"));

        let trailing_brace = format!("{}}}", "{x ".repeat(10_000));
        let srt2 = format!("1\n00:00:01,000 --> 00:00:02,000\n{trailing_brace}\n");
        let doc2 = parse_srt(&srt2).unwrap();
        assert_eq!(
            doc2.events[0].spans[0].content,
            SpanContent::Text(trailing_brace)
        );

        let quoted_lt = "<\"".repeat(15_000);
        let srt3 = format!("1\n00:00:01,000 --> 00:00:02,000\n{quoted_lt}\n");
        let doc3 = parse_srt(&srt3).unwrap();
        assert_eq!(
            doc3.events[0].spans[0].content,
            SpanContent::Text(quoted_lt)
        );
    }

    #[test]
    fn handles_non_ascii_in_ass_blocks_font_attrs_and_hex_colors() {
        let srt = "\
1
00:00:01,000 --> 00:00:02,000
{\\€}{\\aé}{\\日本語}{\\a12€\\an8}<font color=\"red\"\u{00A0}size=\"20\">A</font><font é>B</font><font color=\"#€\">C</font><font color=\"#中文\">D</font>
";
        let doc = parse_srt(srt).unwrap();
        assert_eq!(doc.events.len(), 1);
        assert_eq!(doc.events[0].alignment_override, Some(8));
        assert_eq!(
            doc.events[0].spans[0].content,
            SpanContent::Text("A".into())
        );
        assert!(
            doc.events[0].spans[0]
                .overrides
                .contains(&OverrideOp::PrimaryColor([255, 0, 0]))
        );
        assert!(
            doc.events[0].spans[0]
                .overrides
                .contains(&OverrideOp::FontSize(20.0))
        );
    }

    #[test]
    fn empty_cue_without_blank_line_does_not_swallow_next_cue() {
        let unnumbered = "\
00:00:01,000 --> 00:00:02,000
00:00:03,000 --> 00:00:04,000
Hello
";
        let doc1 = parse_srt(unnumbered).unwrap();
        assert_eq!(doc1.events.len(), 1);
        assert_eq!(doc1.events[0].start_ms, 3000);
        assert_eq!(doc1.events[0].end_ms, 4000);
        assert_eq!(
            doc1.events[0].spans[0].content,
            SpanContent::Text("Hello".into())
        );

        let numbered = "\
1
00:00:01,000 --> 00:00:02,000
2
00:00:03,000 --> 00:00:04,000
World
";
        let doc2 = parse_srt(numbered).unwrap();
        assert_eq!(doc2.events.len(), 1);
        assert_eq!(doc2.events[0].start_ms, 3000);
        assert_eq!(
            doc2.events[0].spans[0].content,
            SpanContent::Text("World".into())
        );

        let numeric_dialogue = "\
1
00:00:01,000 --> 00:00:02,000
42

2
00:00:03,000 --> 00:00:04,000
Answer
";
        let doc3 = parse_srt(numeric_dialogue).unwrap();
        assert_eq!(doc3.events.len(), 2);
        assert_eq!(
            doc3.events[0].spans[0].content,
            SpanContent::Text("42".into())
        );
    }
}
