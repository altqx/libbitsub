//! Shared Intermediate Representation (IR) for text subtitle formats
//! (SRT, WebVTT, full ASS/SSA, and programmatic styled text).
//!
//! Parsed by `text::{srt, vtt, ass}` and rasterized by `text::raster`.

/// Origin text subtitle format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextFormat {
    #[default]
    Plain,
    Srt,
    Vtt,
    Ass,
}

/// Normalized RGBA color (`a = 255` opaque, `a = 0` fully transparent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl AssColor {
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };
    pub const YELLOW: Self = Self {
        r: 255,
        g: 255,
        b: 0,
        a: 255,
    };
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    pub const SHADOW_DEFAULT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 128,
    };
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };

    #[inline]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[inline]
    pub const fn to_array(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// ASS `[Script Info]` metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptInfo {
    pub play_res_x: Option<f32>,
    pub play_res_y: Option<f32>,
    pub layout_res_x: Option<f32>,
    pub layout_res_y: Option<f32>,
    /// Defaults to `true` per modern `libass`.
    pub scaled_border_and_shadow: bool,
    /// `0` = smart top-wider, `1` = greedy EOL, `2` = no auto-wrap, `3` = smart bottom-wider.
    pub wrap_style: u8,
    /// `Collisions: Reverse` stacks newer events below older ones instead of above.
    pub collisions_reverse: bool,
    /// Optional ASS `Timer` percentage (default `100.0`).
    pub timer: f32,
}

impl Default for ScriptInfo {
    fn default() -> Self {
        Self {
            play_res_x: None,
            play_res_y: None,
            layout_res_x: None,
            layout_res_y: None,
            scaled_border_and_shadow: true,
            wrap_style: 0,
            collisions_reverse: false,
            timer: 100.0,
        }
    }
}

impl ScriptInfo {
    /// Resolve effective `(PlayResX, PlayResY)` following `libass/ass.c` rules.
    pub fn resolved_play_res(&self, fallback_w: u16, fallback_h: u16, is_ass: bool) -> (f32, f32) {
        match (self.play_res_x, self.play_res_y) {
            (Some(x), Some(y)) if x > 0.0 && y > 0.0 => (x, y),
            (Some(x), _) if x > 0.0 => {
                let y = if (x - 1280.0).abs() < 0.5 {
                    1024.0
                } else {
                    (x * 3.0 / 4.0).max(1.0)
                };
                (x, y)
            }
            (_, Some(y)) if y > 0.0 => ((y * 4.0 / 3.0).max(1.0), y),
            _ => {
                if is_ass {
                    (384.0, 288.0)
                } else {
                    (fallback_w.max(1) as f32, fallback_h.max(1) as f32)
                }
            }
        }
    }
}

/// ASS `BorderStyle` variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderStyle {
    /// `BorderStyle = 1`: glyph outline + drop shadow.
    #[default]
    OutlineAndShadow,
    /// `BorderStyle = 3`: opaque background box padded by `outline` + shadow.
    OpaqueBox,
    /// `BorderStyle = 4`: `libass` opaque box behind the whole event without per-glyph shadow.
    OpaqueBoxNoShadow,
}

/// Complete style definition (mirrors ASS `[V4+ Styles]` and works for SRT/VTT/Plain too).
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    pub name: String,
    pub font_name: String,
    pub font_size: f32,
    pub primary_color: AssColor,
    pub secondary_color: AssColor,
    pub outline_color: AssColor,
    pub back_color: AssColor,
    /// OpenType weight (`400` normal, `700` bold, or explicit `100..=900`).
    pub bold: u16,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    /// Horizontal scale percentage (default `100.0`).
    pub scale_x: f32,
    /// Vertical scale percentage (default `100.0`).
    pub scale_y: f32,
    /// Inter-character spacing in PlayRes pixels.
    pub spacing: f32,
    /// Z-axis rotation in degrees (counter-clockwise).
    pub angle_z: f32,
    pub border_style: BorderStyle,
    pub outline_x: f32,
    pub outline_y: f32,
    pub shadow_x: f32,
    pub shadow_y: f32,
    /// Numpad alignment `1..=9` (`2` = bottom-center).
    pub alignment: u8,
    pub margin_l: f32,
    pub margin_r: f32,
    pub margin_v: f32,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            name: "Default".to_string(),
            font_name: "Arial".to_string(),
            font_size: 48.0,
            primary_color: AssColor::WHITE,
            secondary_color: AssColor::YELLOW,
            outline_color: AssColor::BLACK,
            back_color: AssColor::SHADOW_DEFAULT,
            bold: 400,
            italic: false,
            underline: false,
            strikeout: false,
            scale_x: 100.0,
            scale_y: 100.0,
            spacing: 0.0,
            angle_z: 0.0,
            border_style: BorderStyle::OutlineAndShadow,
            outline_x: 2.5,
            outline_y: 2.5,
            shadow_x: 1.5,
            shadow_y: 1.5,
            alignment: 2,
            margin_l: 40.0,
            margin_r: 40.0,
            margin_v: 36.0,
        }
    }
}

/// ASS `\p` vector drawing command (and vector `\clip`/`\iclip`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawingCommand {
    /// `m x y` — close previous contour and move to `(x, y)`.
    MoveTo(f32, f32),
    /// `n x y` — move without closing previous contour.
    MoveNoClose(f32, f32),
    /// `l x y` — line to `(x, y)`.
    LineTo(f32, f32),
    /// `b x1 y1 x2 y2 x3 y3` — cubic Bézier curve.
    CubicTo(f32, f32, f32, f32, f32, f32),
    /// `s x1 y1 ...` — cubic B-spline control point.
    SplineStart(f32, f32),
    /// Additional B-spline control point (`s` continuation or `p x y`).
    SplinePoint(f32, f32),
    /// `c` — close active B-spline.
    SplineClose,
}

/// Rectangular or vector clip shape.
#[derive(Debug, Clone, PartialEq)]
pub enum ClipShape {
    Rect {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Vector {
        scale: u8,
        commands: Vec<DrawingCommand>,
    },
}

/// `\clip(...)` or `\iclip(...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipSpec {
    pub inverse: bool,
    pub shape: ClipShape,
}

/// `\fad(t1, t2)` or `\fade(a1, a2, a3, t1, t2, t3, t4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FadeEffect {
    Simple {
        fade_in_ms: u32,
        fade_out_ms: u32,
    },
    /// Alpha values stored in ASS inverted convention (`0` = opaque, `255` = transparent).
    Complex {
        a1: u8,
        a2: u8,
        a3: u8,
        t1: i32,
        t2: i32,
        t3: i32,
        t4: i32,
    },
}

/// `\move(x1, y1, x2, y2[, t1, t2])`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveEffect {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub t1: Option<i32>,
    pub t2: Option<i32>,
}

/// ASS `Effect` column animations (`Banner`, `Scroll up`, `Scroll down`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EventEffect {
    None,
    Banner {
        delay: f32,
        left_to_right: bool,
        fadeaway_width: f32,
    },
    ScrollUp {
        y1: f32,
        y2: f32,
        delay: f32,
        fadeaway_height: f32,
    },
    ScrollDown {
        y1: f32,
        y2: f32,
        delay: f32,
        fadeaway_height: f32,
    },
}

/// Karaoke timing mode (`\k`, `\kf`/`\K`, `\ko`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KaraokeKind {
    /// `\k`: instant color switch from secondary to primary at syllable start.
    Instant,
    /// `\kf` / `\K`: smooth left-to-right fill sweep across syllable duration.
    Fill,
    /// `\ko`: outline/border switches on at syllable start.
    Outline,
}

/// Karaoke timing metadata attached to a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KaraokeTiming {
    pub kind: KaraokeKind,
    pub start_offset_ms: u32,
    pub duration_ms: u32,
}

/// An inline override operation (Tier 1–4 ASS tags, SRT HTML tags, VTT tags).
#[derive(Debug, Clone, PartialEq)]
pub enum OverrideOp {
    FontName(String),
    FontSize(f32),
    Bold(u16),
    Italic(bool),
    Underline(bool),
    StrikeOut(bool),
    PrimaryColor([u8; 3]),
    SecondaryColor([u8; 3]),
    OutlineColor([u8; 3]),
    BackColor([u8; 3]),
    /// Global alpha override (`0` = transparent, `255` = opaque — already normalized!).
    AllAlpha(u8),
    PrimaryAlpha(u8),
    SecondaryAlpha(u8),
    OutlineAlpha(u8),
    BackAlpha(u8),
    Border(f32),
    BorderX(f32),
    BorderY(f32),
    Shadow(f32),
    ShadowX(f32),
    ShadowY(f32),
    Blur(f32),
    BlurEdges(u8),
    ScaleX(f32),
    ScaleY(f32),
    Spacing(f32),
    RotateZ(f32),
    RotateX(f32),
    RotateY(f32),
    ShearX(f32),
    ShearY(f32),
    DrawingBaselineOffset(f32),
    /// Reset inline overrides back to the named style (or event default style if `None`).
    Reset(Option<String>),
    /// Animated clip override inside `\t(...)`.
    Clip(ClipSpec),
}

/// `\t([t1, t2,][accel,] ops...)` animated transform.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimatedTransform {
    pub t1_ms: Option<i32>,
    pub t2_ms: Option<i32>,
    pub accel: f32,
    pub ops: Vec<OverrideOp>,
}

/// Payload inside a single styled span.
#[derive(Debug, Clone, PartialEq)]
pub enum SpanContent {
    Text(String),
    Drawing {
        scale: u8,
        commands: Vec<DrawingCommand>,
    },
    /// Hard line break (`\N`, or newline in SRT/VTT).
    HardBreak,
    /// Soft line break (`\n` in ASS; treated as space under WrapStyle 0/1/3, break under WrapStyle 2).
    SoftBreak,
}

/// A styled span within a `TimedTextEvent`.
#[derive(Debug, Clone, PartialEq)]
pub struct StyledSpan {
    pub content: SpanContent,
    /// Static inline override operations active on this span (applied in order).
    pub overrides: Vec<OverrideOp>,
    /// Animated `\t(...)` transforms active on this span.
    pub transforms: Vec<AnimatedTransform>,
    /// Optional karaoke timing (`\k`, `\kf`, `\ko`, or VTT `<timestamp>`).
    pub karaoke: Option<KaraokeTiming>,
    /// Optional VTT progressive reveal start time (relative to event start, ms).
    pub reveal_offset_ms: Option<u32>,
}

impl StyledSpan {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: SpanContent::Text(text.into()),
            overrides: Vec::new(),
            transforms: Vec::new(),
            karaoke: None,
            reveal_offset_ms: None,
        }
    }
}

/// Optional WebVTT cue box geometry overrides.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VttBoxLayout {
    /// Horizontal box width as fraction `0.0..=1.0` (from `size:N%`).
    pub size_fraction: f32,
    /// Horizontal anchor position as fraction `0.0..=1.0` (from `position:N%`).
    pub position_fraction: Option<f32>,
    /// Vertical line position as fraction `0.0..=1.0` (from `line:N%` or line number).
    pub line_fraction: Option<f32>,
}

/// A single parsed timed text subtitle event.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedTextEvent {
    pub layer: i32,
    pub start_ms: u32,
    pub end_ms: u32,
    pub style_name: String,
    /// Per-event margin overrides (`0.0` means inherit style margin in ASS).
    pub margin_l: f32,
    pub margin_r: f32,
    pub margin_v: f32,
    pub effect: EventEffect,
    /// Optional `\an` alignment override (`1..=9`).
    pub alignment_override: Option<u8>,
    /// Optional absolute `\pos(x, y)` in PlayRes coordinates.
    pub pos: Option<(f32, f32)>,
    /// Optional `\move(...)` animation.
    pub move_effect: Option<MoveEffect>,
    /// Optional `\org(x, y)` rotation pivot in PlayRes coordinates.
    pub origin: Option<(f32, f32)>,
    /// Optional `\fad` / `\fade` animation.
    pub fade: Option<FadeEffect>,
    /// Optional `\clip` / `\iclip` mask.
    pub clip: Option<ClipSpec>,
    /// Optional `\q<0..3>` wrap style override.
    pub wrap_style_override: Option<u8>,
    pub spans: Vec<StyledSpan>,
    pub forced: bool,
    pub vtt_box: Option<VttBoxLayout>,
}

/// Embedded font extracted from ASS `[Fonts]` (UUdecoded SFNT bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedFont {
    pub name: String,
    pub data: Vec<u8>,
}

/// Complete parsed text subtitle document ready for shaping & rasterization.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedTextDocument {
    pub format: TextFormat,
    pub script_info: ScriptInfo,
    pub styles: Vec<TextStyle>,
    pub events: Vec<TimedTextEvent>,
    pub embedded_fonts: Vec<EmbeddedFont>,
}
