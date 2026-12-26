//! Pure-Rust, `wasm32`-compatible text shaping & subtitle rasterization engine
//! (`harfrust` + `swash`/`zeno` + `fontdb` + `unicode-bidi` + `unicode-linebreak`).
//!
//! Consumes [`ParsedTextDocument`] IR produced by `text::{srt, vtt, ass}` (or
//! programmatic [`PlainTextCue`]s) and outputs tightly cropped RGBA [`EncodeCue`]s
//! and [`EncodeRegion`]s ready for PGS, VobSub, MKS, and DVB-SUB encoding.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use fontdb::{Database, ID as FontId, Source as FontSource, Style as FontStyle};
use harfrust::{
    Buffer as HbBuffer, Direction as HbDirection, Font as HbFont, ShapeOptions, ShaperFont,
    shape as hb_shape,
};
use swash::scale::ScaleContext;
use swash::text::{BidiClass as SwashBidiClass, Properties as SwashProps};
use swash::zeno::{
    Cap, Fill, Join, Mask, Origin, Point, Scratch, Stroke, Style as ZenoStyle, Transform, Verb,
};
use swash::{CacheKey, FontRef};
use unicode_bidi::{BidiClass, BidiDataSource, BidiInfo};
use unicode_linebreak::{BreakOpportunity, linebreaks};

use crate::encode::{
    EncodeCue, EncodeError, EncodeRegion, FadeSpec, PixelBuffer, blend_rgba_pixel,
};
use crate::text::ir::*;

// ---------------------------------------------------------------------------
// Public API Types
// ---------------------------------------------------------------------------

/// Configuration for rendering text subtitles into positioned RGBA bitmaps.
#[derive(Debug, Clone, PartialEq)]
pub struct TextRenderOptions {
    /// Target video canvas width in pixels (default `1920`).
    pub screen_width: u16,
    /// Target video canvas height in pixels (default `1080`).
    pub screen_height: u16,
    /// Sampling rate for continuous animations (`\move`, `\t`, `\kf`, `Banner`/`Scroll`,
    /// complex `\fade`, and `\fad` when `optimize_simple_fade == false`).
    /// - `None`: defaults to `23.976` fps.
    /// - `Some(0.0)` (or `<= 0.0`): static midpoint snapshot (no multi-frame sampling).
    /// - `Some(fps)` (`fps > 0.0`): sample continuous animations at `fps` frames/sec.
    pub animation_fps: Option<f32>,
    /// When `true` (default), an event whose ONLY continuous animation is a simple
    /// `\fad(t1, t2)` (and which does not overlap other events during its interval)
    /// emits a single full-opacity [`EncodeCue`] with `fade = Some(FadeSpec { .. })`
    /// so PGS encoders can use palette-only fades. When `false`, `\fad` is sampled
    /// into discrete alpha-scaled frames at `animation_fps`.
    pub optimize_simple_fade: bool,
    /// Fallback style used when a document defines no matching style (e.g. SRT/Plain).
    pub default_style: TextStyle,
    /// Ordered list of extra fallback font family names tried after the requested
    /// family and its metric-compatible aliases.
    pub fallback_font_families: Vec<String>,
}

impl Default for TextRenderOptions {
    fn default() -> Self {
        Self {
            screen_width: 1920,
            screen_height: 1080,
            animation_fps: None,
            optimize_simple_fade: true,
            default_style: TextStyle::default(),
            fallback_font_families: Vec::new(),
        }
    }
}

/// Simple programmatic text subtitle cue (no markup parsing required).
#[derive(Debug, Clone, PartialEq)]
pub struct PlainTextCue {
    pub start_ms: u32,
    pub end_ms: u32,
    pub text: String,
    pub style: Option<TextStyle>,
    pub forced: bool,
}

/// Convert a slice of [`PlainTextCue`]s into a [`ParsedTextDocument`] suitable for
/// [`TextSubtitleEngine::render_document`].
pub fn plain_cues_to_document(
    cues: &[PlainTextCue],
    options: &TextRenderOptions,
) -> ParsedTextDocument {
    let mut styles = vec![options.default_style.clone()];
    let mut events = Vec::with_capacity(cues.len());

    for (idx, cue) in cues.iter().enumerate() {
        let style_name = if let Some(custom) = &cue.style {
            let mut st = custom.clone();
            if st.name.is_empty() || st.name == options.default_style.name {
                st.name = format!("__plain_style_{idx}");
            }
            let name = st.name.clone();
            styles.push(st);
            name
        } else {
            options.default_style.name.clone()
        };

        let mut spans = Vec::new();
        let normalized = cue.text.replace("\r\n", "\n").replace('\r', "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        for (li, line) in lines.iter().enumerate() {
            if li > 0 {
                spans.push(StyledSpan {
                    content: SpanContent::HardBreak,
                    overrides: Vec::new(),
                    transforms: Vec::new(),
                    karaoke: None,
                    reveal_offset_ms: None,
                });
            }
            if !line.is_empty() {
                spans.push(StyledSpan::text(*line));
            }
        }

        events.push(TimedTextEvent {
            layer: 0,
            start_ms: cue.start_ms,
            end_ms: cue.end_ms,
            style_name,
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
            effect: EventEffect::None,
            alignment_override: None,
            pos: None,
            move_effect: None,
            origin: None,
            fade: None,
            clip: None,
            wrap_style_override: None,
            spans,
            forced: cue.forced,
            vtt_box: None,
        });
    }

    ParsedTextDocument {
        format: TextFormat::Plain,
        script_info: ScriptInfo {
            play_res_x: Some(options.screen_width.max(1) as f32),
            play_res_y: Some(options.screen_height.max(1) as f32),
            layout_res_x: None,
            layout_res_y: None,
            scaled_border_and_shadow: true,
            wrap_style: 0,
            collisions_reverse: false,
            timer: 100.0,
        },
        styles,
        events,
        embedded_fonts: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// BiDi Data Source (powered by swash's built-in Unicode tables, zero extra data)
// ---------------------------------------------------------------------------

struct SwashBidiDataSource;

impl BidiDataSource for SwashBidiDataSource {
    #[inline]
    fn bidi_class(&self, c: char) -> BidiClass {
        match SwashProps::from(c).bidi_class() {
            SwashBidiClass::AL => BidiClass::AL,
            SwashBidiClass::AN => BidiClass::AN,
            SwashBidiClass::B => BidiClass::B,
            SwashBidiClass::BN => BidiClass::BN,
            SwashBidiClass::CS => BidiClass::CS,
            SwashBidiClass::EN => BidiClass::EN,
            SwashBidiClass::ES => BidiClass::ES,
            SwashBidiClass::ET => BidiClass::ET,
            SwashBidiClass::FSI => BidiClass::FSI,
            SwashBidiClass::L => BidiClass::L,
            SwashBidiClass::LRE => BidiClass::LRE,
            SwashBidiClass::LRI => BidiClass::LRI,
            SwashBidiClass::LRO => BidiClass::LRO,
            SwashBidiClass::NSM => BidiClass::NSM,
            SwashBidiClass::ON => BidiClass::ON,
            SwashBidiClass::PDF => BidiClass::PDF,
            SwashBidiClass::PDI => BidiClass::PDI,
            SwashBidiClass::R => BidiClass::R,
            SwashBidiClass::RLE => BidiClass::RLE,
            SwashBidiClass::RLI => BidiClass::RLI,
            SwashBidiClass::RLO => BidiClass::RLO,
            SwashBidiClass::S => BidiClass::S,
            SwashBidiClass::WS => BidiClass::WS,
        }
    }
}

// ---------------------------------------------------------------------------
// Font Registry & Fallback Resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum FontKey {
    Engine(FontId),
    Embedded(FontId),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct MatchedFace {
    key: FontKey,
    faux_bold: bool,
    faux_italic: bool,
}

struct LoadedFace {
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    face_index: u32,
    hb_font: HbFont,
    cache_key: CacheKey,
}

impl LoadedFace {
    #[inline]
    fn bytes(&self) -> &[u8] {
        self.data.as_ref().as_ref()
    }

    #[inline]
    fn swash_font_ref(&self) -> Option<FontRef<'_>> {
        let mut r = FontRef::from_index(self.bytes(), self.face_index as usize)?;
        r.key = self.cache_key;
        Some(r)
    }
}

#[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
type FileBytesCache = HashMap<std::path::PathBuf, Arc<dyn AsRef<[u8]> + Send + Sync>>;

fn load_face_from_db(
    db: &Database,
    id: FontId,
    #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
    file_bytes_cache: Option<&mut FileBytesCache>,
) -> Option<LoadedFace> {
    let (src, face_index) = db.face_source(id)?;

    let data: Arc<dyn AsRef<[u8]> + Send + Sync> = match src {
        FontSource::Binary(arc) => arc,
        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        FontSource::SharedFile(_, arc) => arc,
        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        FontSource::File(path) => {
            if let Some(cache) = file_bytes_cache {
                if let Some(existing) = cache.get(&path) {
                    existing.clone()
                } else {
                    let loaded: Arc<dyn AsRef<[u8]> + Send + Sync> =
                        db.with_face_data(id, |bytes, _| {
                            Arc::new(bytes.to_vec()) as Arc<dyn AsRef<[u8]> + Send + Sync>
                        })?;
                    cache.insert(path, loaded.clone());
                    loaded
                }
            } else {
                db.with_face_data(id, |bytes, _| {
                    Arc::new(bytes.to_vec()) as Arc<dyn AsRef<[u8]> + Send + Sync>
                })?
            }
        }
        #[allow(unreachable_patterns)]
        _ => db.with_face_data(id, |bytes, _| {
            Arc::new(bytes.to_vec()) as Arc<dyn AsRef<[u8]> + Send + Sync>
        })?,
    };

    let hb_font = HbFont::new(data.clone(), face_index)?;
    Some(LoadedFace {
        data,
        face_index,
        hb_font,
        cache_key: CacheKey::new(),
    })
}

fn metric_compatible_aliases(family: &str) -> &'static [&'static str] {
    match family.trim().to_ascii_lowercase().as_str() {
        "arial" | "helvetica" | "helvetica neue" | "sans-serif" | "sans" => &[
            "Arial",
            "Liberation Sans",
            "Arimo",
            "DejaVu Sans",
            "Noto Sans",
            "Adwaita Sans",
            "Roboto",
            "FreeSans",
            "Ubuntu",
        ],
        "times new roman" | "times" | "serif" => &[
            "Times New Roman",
            "Liberation Serif",
            "Tinos",
            "DejaVu Serif",
            "Noto Serif",
            "FreeSerif",
        ],
        "courier new" | "courier" | "monospace" | "mono" => &[
            "Courier New",
            "Liberation Mono",
            "Cousine",
            "DejaVu Sans Mono",
            "Noto Sans Mono",
            "Adwaita Mono",
            "JetBrains Mono",
            "FreeMono",
        ],
        "georgia" => &[
            "Georgia",
            "Liberation Serif",
            "DejaVu Serif",
            "Noto Serif",
        ],
        "verdana" | "tahoma" | "trebuchet ms" | "segoe ui" | "calibri" => &[
            "DejaVu Sans",
            "Liberation Sans",
            "Noto Sans",
            "Adwaita Sans",
            "Roboto",
        ],
        "comic sans ms" => &["Comic Sans MS", "Comic Neue", "DejaVu Sans"],
        "impact" => &["Impact", "Anton", "Liberation Sans"],
        _ => &[],
    }
}

#[derive(Clone, Copy)]
struct FallbackCandidate {
    key: FontKey,
    weight: u16,
    italic: bool,
    emb_pen: u32,
}

struct CachedEmbeddedFonts {
    sources: Vec<(String, Arc<Vec<u8>>)>,
    db: Database,
    face_cache: HashMap<FontId, LoadedFace>,
}

impl CachedEmbeddedFonts {
    fn matches(&self, embedded_fonts: &[EmbeddedFont]) -> bool {
        self.sources.len() == embedded_fonts.len()
            && self
                .sources
                .iter()
                .zip(embedded_fonts.iter())
                .all(|((name, arc), ef)| name == &ef.name && arc.as_slice() == ef.data.as_slice())
    }

    fn build(embedded_fonts: &[EmbeddedFont]) -> Self {
        let mut sources = Vec::with_capacity(embedded_fonts.len());
        let mut db = Database::new();
        for ef in embedded_fonts {
            let arc = Arc::new(ef.data.clone());
            if !arc.is_empty() {
                db.load_font_source(FontSource::Binary(arc.clone()));
            }
            sources.push((ef.name.clone(), arc));
        }
        Self {
            sources,
            db,
            face_cache: HashMap::new(),
        }
    }
}

#[inline]
fn cmap_page_has_char(pages: &[u64; 5], ch: char) -> bool {
    let cp = ch as u32;
    if cp <= 0xFFFF {
        let page = (cp >> 8) as usize;
        (pages[page >> 6] & (1u64 << (page & 63))) != 0
    } else {
        (pages[4] & 1) != 0
    }
}

fn build_cmap_pages(fref: &FontRef<'_>) -> [u64; 5] {
    let mut pages = [0u64; 5];
    fref.charmap().enumerate(|cp, gid| {
        if gid != 0 {
            if cp <= 0xFFFF {
                let page = (cp >> 8) as usize;
                pages[page >> 6] |= 1u64 << (page & 63);
            } else {
                pages[4] |= 1;
            }
        }
    });
    pages
}

struct FontResolver<'a> {
    engine_db: &'a Database,
    engine_cache: &'a mut HashMap<FontId, LoadedFace>,
    engine_cmap_pages: &'a mut HashMap<FontId, [u64; 5]>,
    #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
    engine_file_bytes_cache: &'a mut FileBytesCache,
    embedded_db: &'a Database,
    embedded_cache: &'a mut HashMap<FontId, LoadedFace>,
    fallback_candidates: Vec<FallbackCandidate>,
    sorted_fallback_cache: &'a mut HashMap<(u16, bool), Vec<FallbackCandidate>>,
    primary_cache: &'a mut HashMap<(String, u16, bool), Option<MatchedFace>>,
    char_fallback_cache: &'a mut HashMap<(char, u16, bool, FontKey), MatchedFace>,
}

impl<'a> FontResolver<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        engine_db: &'a Database,
        engine_cache: &'a mut HashMap<FontId, LoadedFace>,
        engine_cmap_pages: &'a mut HashMap<FontId, [u64; 5]>,
        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        engine_file_bytes_cache: &'a mut FileBytesCache,
        embedded_db: &'a Database,
        embedded_cache: &'a mut HashMap<FontId, LoadedFace>,
        sorted_fallback_cache: &'a mut HashMap<(u16, bool), Vec<FallbackCandidate>>,
        primary_cache: &'a mut HashMap<(String, u16, bool), Option<MatchedFace>>,
        char_fallback_cache: &'a mut HashMap<(char, u16, bool, FontKey), MatchedFace>,
    ) -> Self {
        let mut fallback_candidates = Vec::with_capacity(embedded_db.len() + engine_db.len());
        for face in embedded_db.faces() {
            fallback_candidates.push(FallbackCandidate {
                key: FontKey::Embedded(face.id),
                weight: face.weight.0,
                italic: matches!(face.style, FontStyle::Italic | FontStyle::Oblique),
                emb_pen: 0,
            });
        }
        for face in engine_db.faces() {
            fallback_candidates.push(FallbackCandidate {
                key: FontKey::Engine(face.id),
                weight: face.weight.0,
                italic: matches!(face.style, FontStyle::Italic | FontStyle::Oblique),
                emb_pen: 50,
            });
        }

        Self {
            engine_db,
            engine_cache,
            engine_cmap_pages,
            #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
            engine_file_bytes_cache,
            embedded_db,
            embedded_cache,
            fallback_candidates,
            sorted_fallback_cache,
            primary_cache,
            char_fallback_cache,
        }
    }

    fn total_face_count(&self) -> usize {
        self.embedded_db.len() + self.engine_db.len()
    }

    fn get_face(&mut self, key: FontKey) -> Option<&LoadedFace> {
        match key {
            FontKey::Engine(id) => {
                if !self.engine_cache.contains_key(&id) {
                    let loaded = load_face_from_db(
                        self.engine_db,
                        id,
                        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
                        Some(self.engine_file_bytes_cache),
                    )?;
                    self.engine_cache.insert(id, loaded);
                }
                self.engine_cache.get(&id)
            }
            FontKey::Embedded(id) => {
                if !self.embedded_cache.contains_key(&id) {
                    let loaded = load_face_from_db(
                        self.embedded_db,
                        id,
                        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
                        None,
                    )?;
                    self.embedded_cache.insert(id, loaded);
                }
                self.embedded_cache.get(&id)
            }
        }
    }

    /// Zero-allocation cmap membership probe: checks already-cached faces or transient
    /// `db.with_face_data` without copying font files or constructing `HbFont`.
    /// Lazily records a 40-byte Unicode 256-codepoint page bitmask per probed engine face
    /// so subsequent characters in uncovered scripts skip file open/mmap in O(1).
    fn face_has_char(&mut self, key: FontKey, ch: char) -> bool {
        match key {
            FontKey::Engine(id) => {
                if let Some(face) = self.engine_cache.get(&id) {
                    return face
                        .swash_font_ref()
                        .is_some_and(|f| f.charmap().map(ch) != 0);
                }
                if let Some(pages) = self.engine_cmap_pages.get(&id) {
                    if !cmap_page_has_char(pages, ch) {
                        return false;
                    }
                }
                #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
                if let Some((FontSource::File(path), face_index)) = self.engine_db.face_source(id) {
                    if let Some(cached) = self.engine_file_bytes_cache.get(&path) {
                        return FontRef::from_index(cached.as_ref().as_ref(), face_index as usize)
                            .is_some_and(|f| f.charmap().map(ch) != 0);
                    }
                }
                let need_pages = !self.engine_cmap_pages.contains_key(&id);
                let mut computed_pages: Option<[u64; 5]> = None;
                let has = self
                    .engine_db
                    .with_face_data(id, |bytes, face_index| {
                        let Some(fref) = FontRef::from_index(bytes, face_index as usize) else {
                            return false;
                        };
                        if need_pages {
                            computed_pages = Some(build_cmap_pages(&fref));
                        }
                        fref.charmap().map(ch) != 0
                    })
                    .unwrap_or(false);
                if let Some(pages) = computed_pages {
                    self.engine_cmap_pages.insert(id, pages);
                }
                has
            }
            FontKey::Embedded(id) => {
                if let Some(face) = self.embedded_cache.get(&id) {
                    return face
                        .swash_font_ref()
                        .is_some_and(|f| f.charmap().map(ch) != 0);
                }
                self.embedded_db
                    .with_face_data(id, |bytes, face_index| {
                        FontRef::from_index(bytes, face_index as usize)
                            .is_some_and(|f| f.charmap().map(ch) != 0)
                    })
                    .unwrap_or(false)
            }
        }
    }

    fn best_in_db(db: &Database, family_lower: &str, weight: u16, italic: bool) -> Option<(FontId, u16, bool)> {
        let mut best: Option<(FontId, u32, u16, bool)> = None;
        for face in db.faces() {
            let matches_family = face
                .families
                .iter()
                .any(|(name, _)| name.to_ascii_lowercase() == family_lower)
                || face.post_script_name.to_ascii_lowercase() == family_lower;
            if !matches_family {
                continue;
            }
            let face_italic = matches!(face.style, FontStyle::Italic | FontStyle::Oblique);
            let italic_pen: u32 = if face_italic == italic { 0 } else { 1000 };
            let weight_pen: u32 = (face.weight.0 as i32 - weight as i32).unsigned_abs();
            let score = italic_pen + weight_pen;
            if best.is_none_or(|b| score < b.1) {
                best = Some((face.id, score, face.weight.0, face_italic));
            }
        }
        best.map(|(id, _, w, it)| (id, w, it))
    }

    fn match_family(
        &self,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> Option<MatchedFace> {
        let lower = family.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        if let Some((id, w, it)) = Self::best_in_db(self.embedded_db, &lower, weight, italic) {
            return Some(MatchedFace {
                key: FontKey::Embedded(id),
                faux_bold: weight >= 600 && w < 550,
                faux_italic: italic && !it,
            });
        }
        if let Some((id, w, it)) = Self::best_in_db(self.engine_db, &lower, weight, italic) {
            return Some(MatchedFace {
                key: FontKey::Engine(id),
                faux_bold: weight >= 600 && w < 550,
                faux_italic: italic && !it,
            });
        }
        None
    }

    fn resolve_primary(
        &mut self,
        requested: &str,
        weight: u16,
        italic: bool,
        fallbacks: &[String],
    ) -> Option<MatchedFace> {
        let cache_key = (requested.to_string(), weight, italic);
        if let Some(&cached) = self.primary_cache.get(&cache_key) {
            return cached;
        }
        let result = self.resolve_primary_uncached(requested, weight, italic, fallbacks);
        self.primary_cache.insert(cache_key, result);
        result
    }

    fn resolve_primary_uncached(
        &self,
        requested: &str,
        weight: u16,
        italic: bool,
        fallbacks: &[String],
    ) -> Option<MatchedFace> {
        // 1. Exact (case-insensitive) requested family
        if let Some(m) = self.match_family(requested, weight, italic) {
            return Some(m);
        }
        // 2. Metric-compatible aliases for requested family
        for &alias in metric_compatible_aliases(requested) {
            if let Some(m) = self.match_family(alias, weight, italic) {
                return Some(m);
            }
        }
        // 3. Caller-provided fallback families
        for fb in fallbacks {
            if let Some(m) = self.match_family(fb, weight, italic) {
                return Some(m);
            }
        }
        // 4. Generic sans-serif aliases
        for &alias in metric_compatible_aliases("sans-serif") {
            if let Some(m) = self.match_family(alias, weight, italic) {
                return Some(m);
            }
        }
        // 5. Any loaded face matching weight/italic closest (embedded first, then engine)
        let mut best: Option<(FontKey, u32, u16, bool)> = None;
        for (db, is_emb) in [(self.embedded_db, true), (self.engine_db, false)] {
            for face in db.faces() {
                let face_italic = matches!(face.style, FontStyle::Italic | FontStyle::Oblique);
                let emb_bonus: u32 = if is_emb { 0 } else { 50 };
                let italic_pen: u32 = if face_italic == italic { 0 } else { 1000 };
                let weight_pen: u32 = (face.weight.0 as i32 - weight as i32).unsigned_abs();
                let score = emb_bonus + italic_pen + weight_pen;
                let key = if is_emb {
                    FontKey::Embedded(face.id)
                } else {
                    FontKey::Engine(face.id)
                };
                if best.is_none_or(|b| score < b.1) {
                    best = Some((key, score, face.weight.0, face_italic));
                }
            }
        }
        best.map(|(key, _, w, it)| MatchedFace {
            key,
            faux_bold: weight >= 600 && w < 550,
            faux_italic: italic && !it,
        })
    }

    fn resolve_for_char(
        &mut self,
        ch: char,
        preferred: MatchedFace,
        weight: u16,
        italic: bool,
        fallbacks: &[String],
    ) -> MatchedFace {
        // Keep control/format chars on preferred font
        if ch.is_control()
            || matches!(
                ch,
                '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
            )
        {
            return preferred;
        }
        let cache_key = (ch, weight, italic, preferred.key);
        if let Some(&cached) = self.char_fallback_cache.get(&cache_key) {
            return cached;
        }

        let resolved = if self.face_has_char(preferred.key, ch) {
            preferred
        } else {
            let mut found = None;
            // Try caller fallback families
            for fb in fallbacks {
                if let Some(cand) = self.match_family(fb, weight, italic) {
                    if self.face_has_char(cand.key, ch) {
                        found = Some(cand);
                        break;
                    }
                }
            }
            if found.is_none() {
                // Ensure candidates are stably sorted by ascending `(score, original_index)` for
                // `(weight, italic)`. Because `sort_by_key` is stable and `score` depends solely on
                // `(emb_pen, face.italic, face.weight)`, the FIRST face containing `ch` is
                // guaranteed to be the exact global minimum-score match — stopping immediately
                // without loading or scanning the remaining faces.
                if !self.sorted_fallback_cache.contains_key(&(weight, italic)) {
                    let mut sorted = self.fallback_candidates.clone();
                    sorted.sort_by_key(|c| {
                        let italic_pen: u32 = if c.italic == italic { 0 } else { 1000 };
                        let weight_pen: u32 = (c.weight as i32 - weight as i32).unsigned_abs();
                        c.emb_pen + italic_pen + weight_pen
                    });
                    self.sorted_fallback_cache.insert((weight, italic), sorted);
                }
                let sorted_len = self
                    .sorted_fallback_cache
                    .get(&(weight, italic))
                    .map_or(0, Vec::len);
                for idx in 0..sorted_len {
                    let cand = self.sorted_fallback_cache.get(&(weight, italic)).unwrap()[idx];
                    if cand.key == preferred.key {
                        continue;
                    }
                    if self.face_has_char(cand.key, ch) {
                        found = Some(MatchedFace {
                            key: cand.key,
                            faux_bold: weight >= 600 && cand.weight < 550,
                            faux_italic: italic && !cand.italic,
                        });
                        break;
                    }
                }
            }
            found.unwrap_or(preferred)
        };

        self.char_fallback_cache.insert(cache_key, resolved);
        resolved
    }
}

// ---------------------------------------------------------------------------
// TextSubtitleEngine
// ---------------------------------------------------------------------------

struct FontStore {
    db: Database,
    face_cache: HashMap<FontId, LoadedFace>,
    cmap_pages_cache: HashMap<FontId, [u64; 5]>,
    #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
    file_bytes_cache: FileBytesCache,
    empty_embedded_db: Database,
    empty_embedded_cache: HashMap<FontId, LoadedFace>,
    embedded_fonts_cache: Option<CachedEmbeddedFonts>,
    /// Persisted caches keyed to `last_fallbacks` and `has_embedded` so repeated
    /// `render_document` / `render_event_at_time` calls skip fallback re-sorting & re-probing.
    last_fallbacks: Vec<String>,
    last_has_embedded: bool,
    sorted_fallback_cache: HashMap<(u16, bool), Vec<FallbackCandidate>>,
    primary_cache: HashMap<(String, u16, bool), Option<MatchedFace>>,
    char_fallback_cache: HashMap<(char, u16, bool, FontKey), MatchedFace>,
}

impl FontStore {
    fn new() -> Self {
        Self {
            db: Database::new(),
            face_cache: HashMap::new(),
            cmap_pages_cache: HashMap::new(),
            #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
            file_bytes_cache: HashMap::new(),
            empty_embedded_db: Database::new(),
            empty_embedded_cache: HashMap::new(),
            embedded_fonts_cache: None,
            last_fallbacks: Vec::new(),
            last_has_embedded: false,
            sorted_fallback_cache: HashMap::new(),
            primary_cache: HashMap::new(),
            char_fallback_cache: HashMap::new(),
        }
    }

    fn invalidate_resolution_caches(&mut self) {
        self.sorted_fallback_cache.clear();
        self.primary_cache.clear();
        self.char_fallback_cache.clear();
    }

    fn make_resolver<'a>(
        &'a mut self,
        embedded_fonts: &[EmbeddedFont],
        fallbacks: &[String],
    ) -> FontResolver<'a> {
        let has_embedded = !embedded_fonts.is_empty();
        let mut embedded_changed = has_embedded != self.last_has_embedded;

        if has_embedded {
            let needs_rebuild = !self
                .embedded_fonts_cache
                .as_ref()
                .is_some_and(|c| c.matches(embedded_fonts));
            if needs_rebuild {
                self.embedded_fonts_cache = Some(CachedEmbeddedFonts::build(embedded_fonts));
                embedded_changed = true;
            }
        }

        if embedded_changed || self.last_fallbacks.as_slice() != fallbacks {
            self.invalidate_resolution_caches();
            self.last_has_embedded = has_embedded;
            self.last_fallbacks.clear();
            self.last_fallbacks.extend(fallbacks.iter().cloned());
        }

        if !has_embedded {
            FontResolver::new(
                &self.db,
                &mut self.face_cache,
                &mut self.cmap_pages_cache,
                #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
                &mut self.file_bytes_cache,
                &self.empty_embedded_db,
                &mut self.empty_embedded_cache,
                &mut self.sorted_fallback_cache,
                &mut self.primary_cache,
                &mut self.char_fallback_cache,
            )
        } else {
            let cached = self.embedded_fonts_cache.as_mut().unwrap();
            FontResolver::new(
                &self.db,
                &mut self.face_cache,
                &mut self.cmap_pages_cache,
                #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
                &mut self.file_bytes_cache,
                &cached.db,
                &mut cached.face_cache,
                &mut self.sorted_fallback_cache,
                &mut self.primary_cache,
                &mut self.char_fallback_cache,
            )
        }
    }
}

/// Pure-Rust, `wasm32`-compatible text shaping and subtitle rasterization engine.
pub struct TextSubtitleEngine {
    font_store: FontStore,
    scale_ctx: ScaleContext,
    zeno_scratch: Scratch,
}

impl Default for TextSubtitleEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl TextSubtitleEngine {
    /// Create a new engine with an empty font database.
    pub fn new() -> Self {
        Self {
            font_store: FontStore::new(),
            scale_ctx: ScaleContext::new(),
            zeno_scratch: Scratch::new(),
        }
    }

    /// Load raw `.ttf`, `.otf`, or `.ttc` font bytes into the engine's in-memory database.
    /// Returns the number of font faces successfully loaded. Works on native and `wasm32`.
    pub fn add_font_data(&mut self, data: Vec<u8>) -> usize {
        if data.is_empty() {
            return 0;
        }
        let ids = self
            .font_store
            .db
            .load_font_source(FontSource::Binary(Arc::new(data)));
        if !ids.is_empty() {
            self.font_store.invalidate_resolution_caches();
        }
        ids.len()
    }

    /// Discover and register operating system fonts (native targets with `system-fonts` feature).
    #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
    pub fn load_system_fonts(&mut self) {
        self.font_store.db.load_system_fonts();
        self.font_store.invalidate_resolution_caches();
    }

    /// Number of font faces currently loaded in the engine.
    pub fn font_count(&self) -> usize {
        self.font_store.db.len()
    }

    /// Convenience helper delegating to [`plain_cues_to_document`].
    pub fn plain_cues_to_document(
        cues: &[PlainTextCue],
        options: &TextRenderOptions,
    ) -> ParsedTextDocument {
        plain_cues_to_document(cues, options)
    }

    /// Render a slice of programmatic [`PlainTextCue`]s into [`EncodeCue`]s.
    pub fn render_plain_cues(
        &mut self,
        cues: &[PlainTextCue],
        options: &TextRenderOptions,
    ) -> Result<Vec<EncodeCue>, EncodeError> {
        let doc = plain_cues_to_document(cues, options);
        self.render_document(&doc, options)
    }

    /// Render all active events in `doc` at the exact timestamp `time_ms` into
    /// tightly cropped RGBA [`EncodeRegion`]s sorted by ASS `layer` ascending.
    pub fn render_event_at_time(
        &mut self,
        doc: &ParsedTextDocument,
        time_ms: u32,
        options: &TextRenderOptions,
    ) -> Result<Vec<EncodeRegion>, EncodeError> {
        validate_options(options)?;
        let mut resolver = self
            .font_store
            .make_resolver(&doc.embedded_fonts, &options.fallback_font_families);
        render_frame_internal(
            doc,
            time_ms,
            options,
            true,
            &mut resolver,
            &mut self.scale_ctx,
            &mut self.zeno_scratch,
        )
    }

    /// Render an entire [`ParsedTextDocument`] into non-overlapping, time-ordered [`EncodeCue`]s.
    ///
    /// - Static intervals and discrete boundaries (`\k`, `\ko`, VTT `reveal_offset_ms`)
    ///   render at exact transition points.
    /// - Simple `\fad(t1, t2)` events with no other continuous animation emit a single
    ///   full-opacity cue carrying `EncodeCue.fade = Some(FadeSpec { .. })` when
    ///   `options.optimize_simple_fade == true`, or sampled frames when `false`.
    /// - Continuous animations (`\move`, `\t`, `\kf`, `Banner`/`Scroll`, complex `\fade`)
    ///   sample at `options.animation_fps.unwrap_or(23.976)` (or a static midpoint snapshot
    ///   when `animation_fps == Some(0.0)`).
    pub fn render_document(
        &mut self,
        doc: &ParsedTextDocument,
        options: &TextRenderOptions,
    ) -> Result<Vec<EncodeCue>, EncodeError> {
        validate_options(options)?;

        let valid_events: Vec<(usize, &TimedTextEvent)> = doc
            .events
            .iter()
            .enumerate()
            .filter(|(_, ev)| ev.end_ms > ev.start_ms)
            .collect();

        if valid_events.is_empty() {
            return Ok(Vec::new());
        }

        let mut resolver = self
            .font_store
            .make_resolver(&doc.embedded_fonts, &options.fallback_font_families);
        let fps = options.animation_fps.unwrap_or(23.976);

        // Collect all exact discrete timeline boundaries plus continuous ramp boundaries
        // (when sampling `fps > 0.0`) so constant plateaus collapse into single frames.
        let mut boundaries = BTreeSet::new();
        for &(ev_idx, ev) in &valid_events {
            boundaries.insert(ev.start_ms);
            boundaries.insert(ev.end_ms);
            for span in &ev.spans {
                if let Some(k) = span.karaoke {
                    if matches!(k.kind, KaraokeKind::Instant | KaraokeKind::Outline) {
                        let t = ev.start_ms.saturating_add(k.start_offset_ms);
                        if t > ev.start_ms && t < ev.end_ms {
                            boundaries.insert(t);
                        }
                    }
                }
                if let Some(rev) = span.reveal_offset_ms {
                    let t = ev.start_ms.saturating_add(rev);
                    if t > ev.start_ms && t < ev.end_ms {
                        boundaries.insert(t);
                    }
                }
            }

            if fps > 0.0
                && !event_qualifies_for_simple_fade_opt(ev_idx, ev, &valid_events, options)
            {
                let insert_inner = |b: &mut BTreeSet<u32>, t: u32| {
                    if t > ev.start_ms && t < ev.end_ms {
                        b.insert(t);
                    }
                };
                match ev.fade {
                    Some(FadeEffect::Simple {
                        fade_in_ms,
                        fade_out_ms,
                    }) => {
                        if fade_in_ms > 0 {
                            insert_inner(&mut boundaries, ev.start_ms.saturating_add(fade_in_ms));
                        }
                        if fade_out_ms > 0 {
                            insert_inner(&mut boundaries, ev.end_ms.saturating_sub(fade_out_ms));
                        }
                    }
                    Some(FadeEffect::Complex { t1, t2, t3, t4, .. }) => {
                        for rel in [t1, t2, t3, t4] {
                            if rel > 0 {
                                insert_inner(
                                    &mut boundaries,
                                    ev.start_ms.saturating_add(rel as u32),
                                );
                            }
                        }
                    }
                    None => {}
                }
                if let Some(mv) = ev.move_effect {
                    if let Some(t1) = mv.t1 {
                        if t1 > 0 {
                            insert_inner(&mut boundaries, ev.start_ms.saturating_add(t1 as u32));
                        }
                    }
                    if let Some(t2) = mv.t2 {
                        if t2 > 0 {
                            insert_inner(&mut boundaries, ev.start_ms.saturating_add(t2 as u32));
                        }
                    }
                }
                for span in &ev.spans {
                    for tr in &span.transforms {
                        if let Some(t1) = tr.t1_ms {
                            if t1 > 0 {
                                insert_inner(
                                    &mut boundaries,
                                    ev.start_ms.saturating_add(t1 as u32),
                                );
                            }
                        }
                        if let Some(t2) = tr.t2_ms {
                            if t2 > 0 {
                                insert_inner(
                                    &mut boundaries,
                                    ev.start_ms.saturating_add(t2 as u32),
                                );
                            }
                        }
                    }
                    if let Some(KaraokeTiming {
                        kind: KaraokeKind::Fill,
                        start_offset_ms,
                        duration_ms,
                    }) = span.karaoke
                    {
                        insert_inner(
                            &mut boundaries,
                            ev.start_ms.saturating_add(start_offset_ms),
                        );
                        insert_inner(
                            &mut boundaries,
                            ev.start_ms
                                .saturating_add(start_offset_ms.saturating_add(duration_ms)),
                        );
                    }
                }
            }
        }

        let points: Vec<u32> = boundaries.into_iter().collect();
        let mut out_cues: Vec<EncodeCue> = Vec::new();
        let mut doc_cache = DocRenderCache::new(doc);

        for (seg_id, win) in points.windows(2).enumerate() {
            let seg_start = win[0];
            let seg_end = win[1];
            if seg_end <= seg_start {
                continue;
            }

            let mut active: Vec<(usize, &TimedTextEvent)> = valid_events
                .iter()
                .copied()
                .filter(|&(_, ev)| ev.start_ms <= seg_start && ev.end_ms >= seg_end)
                .collect();

            if active.is_empty() {
                continue;
            }

            active.sort_by_key(|&(idx, ev)| (ev.layer, idx));
            let any_forced = active.iter().any(|&(_, ev)| ev.forced);

            // Fast-path: single active event whose ONLY continuous animation is simple `\fad(t1, t2)`
            // spanning the full segment, with `optimize_simple_fade == true`.
            if options.optimize_simple_fade && active.len() == 1 {
                let (_, ev) = active[0];
                if ev.start_ms == seg_start
                    && ev.end_ms == seg_end
                    && !event_has_non_simple_fade_continuous_anim(ev)
                {
                    if let Some(FadeEffect::Simple {
                        fade_in_ms,
                        fade_out_ms,
                    }) = ev.fade
                    {
                        if fade_in_ms > 0 || fade_out_ms > 0 {
                            let sample_t = seg_start + (seg_end - seg_start) / 2;
                            let regions = render_frame_internal(
                                doc,
                                sample_t,
                                options,
                                false, // keep full opacity; PGS applies palette fade!
                                &mut resolver,
                                &mut self.scale_ctx,
                                &mut self.zeno_scratch,
                            )?;
                            if !regions.is_empty() {
                                out_cues.push(EncodeCue {
                                    start_ms: seg_start,
                                    end_ms: seg_end,
                                    regions,
                                    forced: any_forced,
                                    fade: Some(FadeSpec {
                                        fade_in_ms,
                                        fade_out_ms,
                                    }),
                                });
                            }
                            continue;
                        }
                    }
                }
            }

            // Check if any active event is actually varying inside `(seg_start, seg_end)`.
            let needs_sampling = if fps <= 0.0 {
                active.iter().any(|&(_, ev)| {
                    event_has_non_simple_fade_continuous_anim(ev)
                        || matches!(
                            ev.fade,
                            Some(FadeEffect::Simple {
                                fade_in_ms,
                                fade_out_ms
                            }) if fade_in_ms > 0 || fade_out_ms > 0
                        )
                })
            } else {
                active
                    .iter()
                    .any(|&(_, ev)| event_is_varying_in_segment(ev, seg_start, seg_end))
            };

            if !needs_sampling {
                let sample_t = seg_start + (seg_end - seg_start) / 2;
                let regions = render_frame_cached(
                    doc,
                    &active,
                    seg_id,
                    seg_start,
                    seg_end,
                    sample_t,
                    options,
                    true,
                    &mut doc_cache,
                    &mut resolver,
                    &mut self.scale_ctx,
                    &mut self.zeno_scratch,
                )?;
                if !regions.is_empty() {
                    push_or_merge_cue(
                        &mut out_cues,
                        EncodeCue {
                            start_ms: seg_start,
                            end_ms: seg_end,
                            regions,
                            forced: any_forced,
                            fade: None,
                        },
                    );
                }
            } else if fps <= 0.0 {
                // Static midpoint snapshot mode.
                let mid_t = seg_start + (seg_end - seg_start) / 2;
                let regions = render_frame_cached(
                    doc,
                    &active,
                    seg_id,
                    seg_start,
                    seg_end,
                    mid_t,
                    options,
                    true,
                    &mut doc_cache,
                    &mut resolver,
                    &mut self.scale_ctx,
                    &mut self.zeno_scratch,
                )?;
                if !regions.is_empty() {
                    push_or_merge_cue(
                        &mut out_cues,
                        EncodeCue {
                            start_ms: seg_start,
                            end_ms: seg_end,
                            regions,
                            forced: any_forced,
                            fade: None,
                        },
                    );
                }
            } else {
                // Sample continuous animation at `fps`.
                let dt_ms = 1000.0 / (fps as f64);
                let dur = (seg_end - seg_start) as f64;
                let num_steps = ((dur / dt_ms).ceil() as usize).max(1);
                for step in 0..num_steps {
                    let f_start = seg_start + ((step as f64) * dt_ms).round() as u32;
                    let f_end = if step + 1 == num_steps {
                        seg_end
                    } else {
                        (seg_start + (((step + 1) as f64) * dt_ms).round() as u32).min(seg_end)
                    };
                    if f_end <= f_start {
                        continue;
                    }
                    let sample_t = f_start + (f_end - f_start) / 2;
                    let regions = render_frame_cached(
                        doc,
                        &active,
                        seg_id,
                        seg_start,
                        seg_end,
                        sample_t,
                        options,
                        true,
                        &mut doc_cache,
                        &mut resolver,
                        &mut self.scale_ctx,
                        &mut self.zeno_scratch,
                    )?;
                    if !regions.is_empty() {
                        push_or_merge_cue(
                            &mut out_cues,
                            EncodeCue {
                                start_ms: f_start,
                                end_ms: f_end,
                                regions,
                                forced: any_forced,
                                fade: None,
                            },
                        );
                    }
                }
            }
        }

        Ok(out_cues)
    }
}

fn validate_options(options: &TextRenderOptions) -> Result<(), EncodeError> {
    if options.screen_width == 0 || options.screen_height == 0 {
        return Err(EncodeError::InvalidDimensions {
            width: options.screen_width,
            height: options.screen_height,
            reason: "screen_width and screen_height must be > 0".to_string(),
        });
    }
    Ok(())
}

fn event_has_non_simple_fade_continuous_anim(ev: &TimedTextEvent) -> bool {
    if ev.move_effect.is_some() || ev.effect != EventEffect::None {
        return true;
    }
    if matches!(ev.fade, Some(FadeEffect::Complex { .. })) {
        return true;
    }
    for span in &ev.spans {
        if !span.transforms.is_empty() {
            return true;
        }
        if matches!(
            span.karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Fill,
                ..
            })
        ) {
            return true;
        }
    }
    false
}

fn event_qualifies_for_simple_fade_opt(
    ev_idx: usize,
    ev: &TimedTextEvent,
    valid_events: &[(usize, &TimedTextEvent)],
    options: &TextRenderOptions,
) -> bool {
    if !options.optimize_simple_fade {
        return false;
    }
    let Some(FadeEffect::Simple {
        fade_in_ms,
        fade_out_ms,
    }) = ev.fade
    else {
        return false;
    };
    if fade_in_ms == 0 && fade_out_ms == 0 {
        return false;
    }
    if event_has_non_simple_fade_continuous_anim(ev) {
        return false;
    }
    for span in &ev.spans {
        if let Some(k) = span.karaoke {
            if matches!(k.kind, KaraokeKind::Instant | KaraokeKind::Outline) {
                let t = ev.start_ms.saturating_add(k.start_offset_ms);
                if t > ev.start_ms && t < ev.end_ms {
                    return false;
                }
            }
        }
        if let Some(rev) = span.reveal_offset_ms {
            let t = ev.start_ms.saturating_add(rev);
            if t > ev.start_ms && t < ev.end_ms {
                return false;
            }
        }
    }
    !valid_events.iter().any(|&(other_idx, other)| {
        other_idx != ev_idx && other.start_ms < ev.end_ms && other.end_ms > ev.start_ms
    })
}

fn event_is_varying_in_segment(ev: &TimedTextEvent, seg_start: u32, seg_end: u32) -> bool {
    let rel_a = seg_start.saturating_sub(ev.start_ms) as f32;
    let rel_b = seg_end.saturating_sub(ev.start_ms) as f32;
    let dur = ev.end_ms.saturating_sub(ev.start_ms).max(1) as f32;

    match ev.effect {
        EventEffect::None => {}
        EventEffect::Banner { delay, .. }
        | EventEffect::ScrollUp { delay, .. }
        | EventEffect::ScrollDown { delay, .. } => {
            if delay > 0.0 {
                return true;
            }
        }
    }

    if let Some(mv) = ev.move_effect {
        if (mv.x1 - mv.x2).abs() > 1e-4 || (mv.y1 - mv.y2).abs() > 1e-4 {
            let t1 = mv.t1.map(|v| v as f32).unwrap_or(0.0);
            let t2 = mv.t2.map(|v| v as f32).unwrap_or(dur);
            if t2 > t1 && rel_a < t2 && rel_b > t1 {
                return true;
            }
        }
    }

    match ev.fade {
        None => {}
        Some(FadeEffect::Simple {
            fade_in_ms,
            fade_out_ms,
        }) => {
            if fade_in_ms > 0 && rel_a < fade_in_ms as f32 {
                return true;
            }
            if fade_out_ms > 0 && rel_b > (dur - fade_out_ms as f32) {
                return true;
            }
        }
        Some(FadeEffect::Complex {
            a1,
            a2,
            a3,
            t1,
            t2,
            t3,
            t4,
        }) => {
            let f1 = t1 as f32;
            let f2 = t2 as f32;
            let f3 = t3 as f32;
            let f4 = t4 as f32;
            if a1 != a2 && f2 > f1 && rel_a < f2 && rel_b > f1 {
                return true;
            }
            if a2 != a3 && f4 > f3 && rel_a < f4 && rel_b > f3 {
                return true;
            }
        }
    }

    for span in &ev.spans {
        for tr in &span.transforms {
            if !tr.ops.is_empty() {
                let t1 = tr.t1_ms.map(|v| v as f32).unwrap_or(0.0);
                let t2 = tr.t2_ms.map(|v| v as f32).unwrap_or(dur);
                if t2 > t1 && rel_a < t2 && rel_b > t1 {
                    return true;
                }
            }
        }
        if let Some(KaraokeTiming {
            kind: KaraokeKind::Fill,
            start_offset_ms,
            duration_ms,
        }) = span.karaoke
        {
            if duration_ms > 0 {
                let ks = start_offset_ms as f32;
                let ke = ks + duration_ms as f32;
                if rel_a < ke && rel_b > ks {
                    return true;
                }
            }
        }
    }

    false
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EventAnimKind {
    Static,
    PureFade,
    PureMove,
    PureRectClip,
    Dynamic,
}

fn event_has_static_vector_clip(ev: &TimedTextEvent) -> bool {
    if matches!(
        ev.clip,
        Some(ClipSpec {
            shape: ClipShape::Vector { .. },
            ..
        })
    ) {
        return true;
    }
    for span in &ev.spans {
        for op in &span.overrides {
            if matches!(
                op,
                OverrideOp::Clip(ClipSpec {
                    shape: ClipShape::Vector { .. },
                    ..
                })
            ) {
                return true;
            }
        }
    }
    false
}

fn classify_event(ev: &TimedTextEvent) -> EventAnimKind {
    for span in &ev.spans {
        if matches!(
            span.karaoke,
            Some(KaraokeTiming {
                kind: KaraokeKind::Fill,
                ..
            })
        ) {
            return EventAnimKind::Dynamic;
        }
    }

    let has_transforms = ev.spans.iter().any(|s| !s.transforms.is_empty());
    let has_move = ev.move_effect.is_some();
    let has_effect = ev.effect != EventEffect::None;
    let has_fade = ev.fade.is_some();

    if has_transforms {
        if has_move || has_effect || event_has_static_vector_clip(ev) {
            return EventAnimKind::Dynamic;
        }
        for span in &ev.spans {
            for tr in &span.transforms {
                for op in &tr.ops {
                    if !matches!(
                        op,
                        OverrideOp::Clip(ClipSpec {
                            shape: ClipShape::Rect { .. },
                            ..
                        })
                    ) {
                        return EventAnimKind::Dynamic;
                    }
                }
            }
        }
        return EventAnimKind::PureRectClip;
    }

    if has_move || has_effect {
        if ev.origin.is_some() {
            return EventAnimKind::Dynamic;
        }
        return EventAnimKind::PureMove;
    }

    if has_fade {
        // Vector clip + fade multiplies in `(a * fade) * cov / 255` order; fall back to Dynamic
        // to preserve exact 0-LSB rounding parity.
        if event_has_static_vector_clip(ev) {
            return EventAnimKind::Dynamic;
        }
        return EventAnimKind::PureFade;
    }

    EventAnimKind::Static
}

fn event_discrete_phase(ev: &TimedTextEvent, time_ms: u32) -> u64 {
    let rel_ms = time_ms.saturating_sub(ev.start_ms);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (idx, span) in ev.spans.iter().enumerate() {
        let mut bits: u64 = 0;
        if let Some(rev) = span.reveal_offset_ms {
            if rel_ms >= rev {
                bits |= 1;
            }
        }
        if let Some(k) = span.karaoke {
            if matches!(k.kind, KaraokeKind::Instant | KaraokeKind::Outline)
                && rel_ms >= k.start_offset_ms
            {
                bits |= 2;
            }
        }
        if bits != 0 {
            h ^= ((idx as u64) << 2) | bits;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

#[inline]
fn event_is_auto_positioned(ev: &TimedTextEvent) -> bool {
    ev.move_effect.is_none()
        && ev.pos.is_none()
        && ev.effect == EventEffect::None
        && ev.vtt_box.is_none_or(|v| v.line_fraction.is_none())
}

fn push_or_merge_cue(out: &mut Vec<EncodeCue>, cue: EncodeCue) {
    if let Some(last) = out.last_mut() {
        if last.end_ms == cue.start_ms
            && last.forced == cue.forced
            && last.fade.is_none()
            && cue.fade.is_none()
            && last.regions == cue.regions
        {
            last.end_ms = cue.end_ms;
            return;
        }
    }
    out.push(cue);
}

// ---------------------------------------------------------------------------
// Style Resolution & Time Interpolation (`\t`, `\fad`, `\fade`, `\move`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedSpanStyle {
    font_name: String,
    font_size: f32,
    bold: u16,
    italic: bool,
    underline: bool,
    strikeout: bool,
    primary_color: [f32; 4],
    secondary_color: [f32; 4],
    outline_color: [f32; 4],
    back_color: [f32; 4],
    border_style: BorderStyle,
    outline_x: f32,
    outline_y: f32,
    shadow_x: f32,
    shadow_y: f32,
    blur: f32,
    blur_edges: u8,
    scale_x: f32,
    scale_y: f32,
    spacing: f32,
    rotate_z: f32,
    rotate_x: f32,
    rotate_y: f32,
    shear_x: f32,
    shear_y: f32,
    pbo: f32,
}

impl ResolvedSpanStyle {
    fn from_style(style: &TextStyle) -> Self {
        Self {
            font_name: style.font_name.clone(),
            font_size: style.font_size.max(1.0),
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strikeout: style.strikeout,
            primary_color: color_to_f32(style.primary_color),
            secondary_color: color_to_f32(style.secondary_color),
            outline_color: color_to_f32(style.outline_color),
            back_color: color_to_f32(style.back_color),
            border_style: style.border_style,
            outline_x: style.outline_x.max(0.0),
            outline_y: style.outline_y.max(0.0),
            shadow_x: style.shadow_x,
            shadow_y: style.shadow_y,
            blur: 0.0,
            blur_edges: 0,
            scale_x: style.scale_x.max(0.0),
            scale_y: style.scale_y.max(0.0),
            spacing: style.spacing,
            rotate_z: style.angle_z,
            rotate_x: 0.0,
            rotate_y: 0.0,
            shear_x: 0.0,
            shear_y: 0.0,
            pbo: 0.0,
        }
    }

    fn apply_op(
        &mut self,
        op: &OverrideOp,
        base_style: &TextStyle,
        doc: &ParsedTextDocument,
        event_clip: &mut Option<ClipSpec>,
    ) {
        match op {
            OverrideOp::FontName(name) => {
                if name.is_empty() {
                    self.font_name = base_style.font_name.clone();
                } else {
                    self.font_name = name.clone();
                }
            }
            OverrideOp::FontSize(s) => self.font_size = (*s).max(1.0),
            OverrideOp::Bold(w) => self.bold = *w,
            OverrideOp::Italic(b) => self.italic = *b,
            OverrideOp::Underline(b) => self.underline = *b,
            OverrideOp::StrikeOut(b) => self.strikeout = *b,
            OverrideOp::PrimaryColor([r, g, b]) => {
                self.primary_color[0] = *r as f32;
                self.primary_color[1] = *g as f32;
                self.primary_color[2] = *b as f32;
            }
            OverrideOp::SecondaryColor([r, g, b]) => {
                self.secondary_color[0] = *r as f32;
                self.secondary_color[1] = *g as f32;
                self.secondary_color[2] = *b as f32;
            }
            OverrideOp::OutlineColor([r, g, b]) => {
                self.outline_color[0] = *r as f32;
                self.outline_color[1] = *g as f32;
                self.outline_color[2] = *b as f32;
            }
            OverrideOp::BackColor([r, g, b]) => {
                self.back_color[0] = *r as f32;
                self.back_color[1] = *g as f32;
                self.back_color[2] = *b as f32;
            }
            OverrideOp::AllAlpha(a) => {
                let af = *a as f32;
                self.primary_color[3] = af;
                self.secondary_color[3] = af;
                self.outline_color[3] = af;
                self.back_color[3] = af;
            }
            OverrideOp::PrimaryAlpha(a) => self.primary_color[3] = *a as f32,
            OverrideOp::SecondaryAlpha(a) => self.secondary_color[3] = *a as f32,
            OverrideOp::OutlineAlpha(a) => self.outline_color[3] = *a as f32,
            OverrideOp::BackAlpha(a) => self.back_color[3] = *a as f32,
            OverrideOp::Border(b) => {
                let v = (*b).max(0.0);
                self.outline_x = v;
                self.outline_y = v;
            }
            OverrideOp::BorderX(b) => self.outline_x = (*b).max(0.0),
            OverrideOp::BorderY(b) => self.outline_y = (*b).max(0.0),
            OverrideOp::Shadow(s) => {
                self.shadow_x = *s;
                self.shadow_y = *s;
            }
            OverrideOp::ShadowX(s) => self.shadow_x = *s,
            OverrideOp::ShadowY(s) => self.shadow_y = *s,
            OverrideOp::Blur(r) => self.blur = (*r).max(0.0),
            OverrideOp::BlurEdges(n) => self.blur_edges = (*n).min(127),
            OverrideOp::ScaleX(s) => self.scale_x = (*s).max(0.0),
            OverrideOp::ScaleY(s) => self.scale_y = (*s).max(0.0),
            OverrideOp::Spacing(s) => self.spacing = *s,
            OverrideOp::RotateZ(a) => self.rotate_z = *a,
            OverrideOp::RotateX(a) => self.rotate_x = *a,
            OverrideOp::RotateY(a) => self.rotate_y = *a,
            OverrideOp::ShearX(s) => self.shear_x = *s,
            OverrideOp::ShearY(s) => self.shear_y = *s,
            OverrideOp::DrawingBaselineOffset(p) => self.pbo = *p,
            OverrideOp::Reset(target_name) => {
                let reset_style = target_name
                    .as_deref()
                    .and_then(|name| find_style_by_name(doc, name))
                    .unwrap_or(base_style);
                *self = Self::from_style(reset_style);
            }
            OverrideOp::Clip(clip) => {
                *event_clip = Some(clip.clone());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_transform(
        &mut self,
        tr: &AnimatedTransform,
        rel_ms: f32,
        dur_ms: f32,
        base_style: &TextStyle,
        doc: &ParsedTextDocument,
        event_clip: &mut Option<ClipSpec>,
        play_res_x: f32,
        play_res_y: f32,
    ) {
        let t1 = tr.t1_ms.map(|v| v as f32).unwrap_or(0.0);
        let t2 = tr.t2_ms.map(|v| v as f32).unwrap_or(dur_ms);
        let k = if rel_ms <= t1 {
            0.0
        } else if rel_ms >= t2 || t2 <= t1 {
            1.0
        } else {
            let u = ((rel_ms - t1) / (t2 - t1)).clamp(0.0, 1.0);
            if tr.accel > 0.0 && (tr.accel - 1.0).abs() > 1e-6 {
                u.powf(tr.accel)
            } else {
                u
            }
        };
        if k <= 0.0 {
            return;
        }
        if k >= 1.0 {
            for op in &tr.ops {
                self.apply_op(op, base_style, doc, event_clip);
            }
            return;
        }
        for op in &tr.ops {
            match op {
                OverrideOp::FontSize(v) => self.font_size = lerp(self.font_size, (*v).max(1.0), k),
                OverrideOp::PrimaryColor([r, g, b]) => {
                    self.primary_color[0] = lerp(self.primary_color[0], *r as f32, k);
                    self.primary_color[1] = lerp(self.primary_color[1], *g as f32, k);
                    self.primary_color[2] = lerp(self.primary_color[2], *b as f32, k);
                }
                OverrideOp::SecondaryColor([r, g, b]) => {
                    self.secondary_color[0] = lerp(self.secondary_color[0], *r as f32, k);
                    self.secondary_color[1] = lerp(self.secondary_color[1], *g as f32, k);
                    self.secondary_color[2] = lerp(self.secondary_color[2], *b as f32, k);
                }
                OverrideOp::OutlineColor([r, g, b]) => {
                    self.outline_color[0] = lerp(self.outline_color[0], *r as f32, k);
                    self.outline_color[1] = lerp(self.outline_color[1], *g as f32, k);
                    self.outline_color[2] = lerp(self.outline_color[2], *b as f32, k);
                }
                OverrideOp::BackColor([r, g, b]) => {
                    self.back_color[0] = lerp(self.back_color[0], *r as f32, k);
                    self.back_color[1] = lerp(self.back_color[1], *g as f32, k);
                    self.back_color[2] = lerp(self.back_color[2], *b as f32, k);
                }
                OverrideOp::AllAlpha(a) => {
                    let af = *a as f32;
                    self.primary_color[3] = lerp(self.primary_color[3], af, k);
                    self.secondary_color[3] = lerp(self.secondary_color[3], af, k);
                    self.outline_color[3] = lerp(self.outline_color[3], af, k);
                    self.back_color[3] = lerp(self.back_color[3], af, k);
                }
                OverrideOp::PrimaryAlpha(a) => {
                    self.primary_color[3] = lerp(self.primary_color[3], *a as f32, k);
                }
                OverrideOp::SecondaryAlpha(a) => {
                    self.secondary_color[3] = lerp(self.secondary_color[3], *a as f32, k);
                }
                OverrideOp::OutlineAlpha(a) => {
                    self.outline_color[3] = lerp(self.outline_color[3], *a as f32, k);
                }
                OverrideOp::BackAlpha(a) => {
                    self.back_color[3] = lerp(self.back_color[3], *a as f32, k);
                }
                OverrideOp::Border(b) => {
                    let v = (*b).max(0.0);
                    self.outline_x = lerp(self.outline_x, v, k);
                    self.outline_y = lerp(self.outline_y, v, k);
                }
                OverrideOp::BorderX(b) => self.outline_x = lerp(self.outline_x, (*b).max(0.0), k),
                OverrideOp::BorderY(b) => self.outline_y = lerp(self.outline_y, (*b).max(0.0), k),
                OverrideOp::Shadow(s) => {
                    self.shadow_x = lerp(self.shadow_x, *s, k);
                    self.shadow_y = lerp(self.shadow_y, *s, k);
                }
                OverrideOp::ShadowX(s) => self.shadow_x = lerp(self.shadow_x, *s, k),
                OverrideOp::ShadowY(s) => self.shadow_y = lerp(self.shadow_y, *s, k),
                OverrideOp::Blur(r) => self.blur = lerp(self.blur, (*r).max(0.0), k),
                OverrideOp::BlurEdges(n) => {
                    self.blur_edges = lerp(self.blur_edges as f32, (*n).min(127) as f32, k)
                        .round()
                        .clamp(0.0, 127.0) as u8;
                }
                OverrideOp::ScaleX(s) => self.scale_x = lerp(self.scale_x, (*s).max(0.0), k),
                OverrideOp::ScaleY(s) => self.scale_y = lerp(self.scale_y, (*s).max(0.0), k),
                OverrideOp::Spacing(s) => self.spacing = lerp(self.spacing, *s, k),
                OverrideOp::RotateZ(a) => self.rotate_z = lerp(self.rotate_z, *a, k),
                OverrideOp::RotateX(a) => self.rotate_x = lerp(self.rotate_x, *a, k),
                OverrideOp::RotateY(a) => self.rotate_y = lerp(self.rotate_y, *a, k),
                OverrideOp::ShearX(s) => self.shear_x = lerp(self.shear_x, *s, k),
                OverrideOp::ShearY(s) => self.shear_y = lerp(self.shear_y, *s, k),
                OverrideOp::DrawingBaselineOffset(p) => self.pbo = lerp(self.pbo, *p, k),
                OverrideOp::Clip(target_clip) => {
                    if let ClipSpec {
                        inverse: tgt_inv,
                        shape:
                            ClipShape::Rect {
                                x1: bx1,
                                y1: by1,
                                x2: bx2,
                                y2: by2,
                            },
                    } = target_clip
                    {
                        let start_rect = match event_clip.as_ref() {
                            Some(ClipSpec {
                                inverse: cur_inv,
                                shape:
                                    ClipShape::Rect {
                                        x1: ax1,
                                        y1: ay1,
                                        x2: ax2,
                                        y2: ay2,
                                    },
                            }) if cur_inv == tgt_inv => Some((*ax1, *ay1, *ax2, *ay2)),
                            None => Some((0.0, 0.0, play_res_x, play_res_y)),
                            _ => None,
                        };
                        if let Some((ax1, ay1, ax2, ay2)) = start_rect {
                            *event_clip = Some(ClipSpec {
                                inverse: *tgt_inv,
                                shape: ClipShape::Rect {
                                    x1: lerp(ax1, *bx1, k),
                                    y1: lerp(ay1, *by1, k),
                                    x2: lerp(ax2, *bx2, k),
                                    y2: lerp(ay2, *by2, k),
                                },
                            });
                        } else if k >= 0.5 {
                            *event_clip = Some(target_clip.clone());
                        }
                    } else if k >= 0.5 {
                        *event_clip = Some(target_clip.clone());
                    }
                }
                other => {
                    if k >= 0.5 {
                        self.apply_op(other, base_style, doc, event_clip);
                    }
                }
            }
        }
    }
}

#[inline]
fn color_to_f32(c: AssColor) -> [f32; 4] {
    [c.r as f32, c.g as f32, c.b as f32, c.a as f32]
}

#[inline]
fn f32_to_rgba(c: [f32; 4]) -> [u8; 4] {
    [
        c[0].round().clamp(0.0, 255.0) as u8,
        c[1].round().clamp(0.0, 255.0) as u8,
        c[2].round().clamp(0.0, 255.0) as u8,
        c[3].round().clamp(0.0, 255.0) as u8,
    ]
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn find_style_by_name<'a>(doc: &'a ParsedTextDocument, name: &str) -> Option<&'a TextStyle> {
    let trimmed = name.trim_start_matches('*');
    doc.styles
        .iter()
        .find(|s| s.name == trimmed)
        .or_else(|| {
            doc.styles
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(trimmed))
        })
}

fn resolve_event_base_style<'a>(
    doc: &'a ParsedTextDocument,
    event: &TimedTextEvent,
    options: &'a TextRenderOptions,
) -> &'a TextStyle {
    find_style_by_name(doc, &event.style_name)
        .or_else(|| doc.styles.first())
        .unwrap_or(&options.default_style)
}

fn compute_fade_alpha(
    fade: Option<FadeEffect>,
    rel_ms: f32,
    dur_ms: f32,
    apply_simple_fade: bool,
) -> f32 {
    match fade {
        None => 1.0,
        Some(FadeEffect::Simple {
            fade_in_ms,
            fade_out_ms,
        }) => {
            if !apply_simple_fade {
                return 1.0;
            }
            let mut alpha = 1.0f32;
            if fade_in_ms > 0 {
                let fin = fade_in_ms as f32;
                if rel_ms < fin {
                    alpha *= (rel_ms / fin).clamp(0.0, 1.0);
                }
            }
            if fade_out_ms > 0 {
                let fout = fade_out_ms as f32;
                let rem = dur_ms - rel_ms;
                if rem < fout {
                    alpha *= (rem / fout).clamp(0.0, 1.0);
                }
            }
            alpha.clamp(0.0, 1.0)
        }
        Some(FadeEffect::Complex {
            a1,
            a2,
            a3,
            t1,
            t2,
            t3,
            t4,
        }) => {
            // Complex fade alphas are ASS inverted (`0` = opaque, `255` = transparent).
            let op1 = (255.0 - a1 as f32) / 255.0;
            let op2 = (255.0 - a2 as f32) / 255.0;
            let op3 = (255.0 - a3 as f32) / 255.0;
            let t = rel_ms;
            let f1 = t1 as f32;
            let f2 = t2 as f32;
            let f3 = t3 as f32;
            let f4 = t4 as f32;
            let op = if t <= f1 {
                op1
            } else if t < f2 {
                lerp(op1, op2, (t - f1) / (f2 - f1))
            } else if t <= f3 {
                op2
            } else if t < f4 {
                lerp(op2, op3, (t - f3) / (f4 - f3))
            } else {
                op3
            };
            op.clamp(0.0, 1.0)
        }
    }
}

// ---------------------------------------------------------------------------
// Scaling & Coordinate Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct RenderScales {
    screen_w: f32,
    screen_h: f32,
    play_res_x: f32,
    play_res_y: f32,
    scale_x: f32,
    scale_y: f32,
    border_scale_x: f32,
    border_scale_y: f32,
    blur_scale: f32,
    perspective_dist: f32,
}

impl RenderScales {
    fn from_doc(doc: &ParsedTextDocument, options: &TextRenderOptions) -> Self {
        let screen_w = options.screen_width.max(1) as f32;
        let screen_h = options.screen_height.max(1) as f32;
        let (play_x, play_y) = doc.script_info.resolved_play_res(
            options.screen_width,
            options.screen_height,
            doc.format == TextFormat::Ass,
        );
        let scale_x = screen_w / play_x;
        let scale_y = screen_h / play_y;

        let layout_x = doc.script_info.layout_res_x.filter(|&v| v > 0.0);
        let layout_y = doc.script_info.layout_res_y.filter(|&v| v > 0.0);

        let blur_scale = screen_h / layout_y.unwrap_or(play_y);
        let (border_scale_x, border_scale_y) = if doc.script_info.scaled_border_and_shadow {
            (scale_x, scale_y)
        } else {
            (
                layout_x.map_or(1.0, |lx| screen_w / lx),
                layout_y.map_or(1.0, |ly| screen_h / ly),
            )
        };

        // libass perspective camera distance (~312.5 at 288p -> ~1172 at 1080p).
        let perspective_dist = 312.5 * (screen_h / 288.0).max(1.0);

        Self {
            screen_w,
            screen_h,
            play_res_x: play_x,
            play_res_y: play_y,
            scale_x,
            scale_y,
            border_scale_x,
            border_scale_y,
            blur_scale,
            perspective_dist,
        }
    }
}

// ---------------------------------------------------------------------------
// Path Construction, ASS `\p` Drawing (incl. Cubic B-Splines), & 3D Projection
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct VectorPath {
    points: Vec<Point>,
    verbs: Vec<Verb>,
}

impl VectorPath {
    fn is_empty(&self) -> bool {
        self.verbs.is_empty()
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.points.push(Point::new(x, y));
        self.verbs.push(Verb::MoveTo);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.points.push(Point::new(x, y));
        self.verbs.push(Verb::LineTo);
    }

    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.points.push(Point::new(c1x, c1y));
        self.points.push(Point::new(c2x, c2y));
        self.points.push(Point::new(x, y));
        self.verbs.push(Verb::CurveTo);
    }

    fn close(&mut self) {
        self.verbs.push(Verb::Close);
    }

    fn push_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.move_to(x, y);
        self.line_to(x + w, y);
        self.line_to(x + w, y + h);
        self.line_to(x, y + h);
        self.close();
    }

    fn bounds(&self) -> Option<(f32, f32, f32, f32)> {
        if self.points.is_empty() {
            return None;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &self.points {
            if p.x.is_finite() && p.y.is_finite() {
                min_x = min_x.min(p.x);
                min_y = min_y.min(p.y);
                max_x = max_x.max(p.x);
                max_y = max_y.max(p.y);
            }
        }
        if min_x.is_finite() {
            Some((min_x, min_y, max_x, max_y))
        } else {
            None
        }
    }

    fn translate(&mut self, dx: f32, dy: f32) {
        for p in &mut self.points {
            p.x += dx;
            p.y += dy;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_transformed_3d(
        &mut self,
        src: &VectorPath,
        org_x: f32,
        org_y: f32,
        rot_x_deg: f32,
        rot_y_deg: f32,
        rot_z_deg: f32,
        shear_x: f32,
        shear_y: f32,
        dist: f32,
    ) {
        let has_shear = shear_x.abs() > 1e-6 || shear_y.abs() > 1e-6;
        let has_rot = rot_x_deg.abs() > 1e-5 || rot_y_deg.abs() > 1e-5 || rot_z_deg.abs() > 1e-5;
        if !has_shear && !has_rot {
            self.points.extend_from_slice(&src.points);
            self.verbs.extend_from_slice(&src.verbs);
            return;
        }

        let rz = (-rot_z_deg).to_radians();
        let rx = rot_x_deg.to_radians();
        let ry = (-rot_y_deg).to_radians();
        let (sz, cz) = rz.sin_cos();
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();

        self.points.reserve(src.points.len());
        self.verbs.extend_from_slice(&src.verbs);
        for &p in &src.points {
            let mut dx = p.x - org_x;
            let mut dy = p.y - org_y;
            if has_shear {
                let nx = dx + shear_x * dy;
                let ny = dy + shear_y * dx;
                dx = nx;
                dy = ny;
            }
            if has_rot {
                // Rz
                let x1 = dx * cz - dy * sz;
                let y1 = dx * sz + dy * cz;
                // Ry
                let x2 = x1 * cy;
                let y2 = y1;
                let z2 = -x1 * sy;
                // Rx
                let x3 = x2;
                let y3 = y2 * cx - z2 * sx;
                let z3 = y2 * sx + z2 * cx;
                let denom = (dist + z3).max(dist * 0.05);
                let persp = dist / denom;
                dx = x3 * persp;
                dy = y3 * persp;
            }
            self.points.push(Point::new(org_x + dx, org_y + dy));
        }
    }
}

/// Convert ASS `\p` drawing commands (including uniform cubic B-splines `s`/`p`/`c`)
/// into a `VectorPath` scaled by `(sx, sy)`.
fn build_drawing_path(commands: &[DrawingCommand], scale: u8, sx: f32, sy: f32) -> VectorPath {
    let shift = scale.saturating_sub(1).min(20);
    let inv_scale = 1.0 / ((1u32 << shift) as f32);
    let kx = inv_scale * sx;
    let ky = inv_scale * sy;

    let mut path = VectorPath::default();
    let mut cur = Point::new(0.0, 0.0);
    let mut contour_open = false;
    let mut spline_pts: Vec<Point> = Vec::new();

    let flush_spline = |path: &mut VectorPath,
                        pts: &mut Vec<Point>,
                        closed: bool,
                        cur: &mut Point| {
        if pts.is_empty() {
            return;
        }
        if pts.len() < 4 {
            for &p in pts.iter().skip(1) {
                path.line_to(p.x, p.y);
                *cur = p;
            }
            if closed {
                path.close();
            }
            pts.clear();
            return;
        }
        // Uniform cubic B-spline to cubic Bézier conversion (matches libass/ass_drawing.c).
        if closed {
            let n = pts.len();
            // Move/line to exact evaluation point matching segment i = 0 (`p0=pts[n-1], p1=pts[0], p2=pts[1]`).
            let p_start = bspline_eval(pts[n - 1], pts[0], pts[1]);
            path.line_to(p_start.x, p_start.y);
            for i in 0..n {
                let p1 = pts[i];
                let p2 = pts[(i + 1) % n];
                let p3 = pts[(i + 2) % n];
                let (c1, c2, end) = bspline_segment_to_bezier(p1, p2, p3);
                path.curve_to(c1.x, c1.y, c2.x, c2.y, end.x, end.y);
                *cur = end;
            }
            path.close();
        } else {
            // Open spline: triple endpoint multiplicity anchors curve exactly at P0 and Pn.
            let mut ext = Vec::with_capacity(pts.len() + 4);
            ext.push(pts[0]);
            ext.push(pts[0]);
            ext.extend_from_slice(pts);
            let last = *pts.last().unwrap();
            ext.push(last);
            ext.push(last);
            for i in 0..ext.len().saturating_sub(3) {
                let (c1, c2, end) = bspline_segment_to_bezier(ext[i + 1], ext[i + 2], ext[i + 3]);
                path.curve_to(c1.x, c1.y, c2.x, c2.y, end.x, end.y);
                *cur = end;
            }
        }
        pts.clear();
    };

    for &cmd in commands {
        match cmd {
            DrawingCommand::MoveTo(x, y) => {
                flush_spline(&mut path, &mut spline_pts, false, &mut cur);
                if contour_open {
                    path.close();
                }
                cur = Point::new(x * kx, y * ky);
                path.move_to(cur.x, cur.y);
                contour_open = true;
            }
            DrawingCommand::MoveNoClose(x, y) => {
                flush_spline(&mut path, &mut spline_pts, false, &mut cur);
                cur = Point::new(x * kx, y * ky);
                path.move_to(cur.x, cur.y);
                contour_open = true;
            }
            DrawingCommand::LineTo(x, y) => {
                flush_spline(&mut path, &mut spline_pts, false, &mut cur);
                if !contour_open {
                    path.move_to(cur.x, cur.y);
                    contour_open = true;
                }
                cur = Point::new(x * kx, y * ky);
                path.line_to(cur.x, cur.y);
            }
            DrawingCommand::CubicTo(x1, y1, x2, y2, x3, y3) => {
                flush_spline(&mut path, &mut spline_pts, false, &mut cur);
                if !contour_open {
                    path.move_to(cur.x, cur.y);
                    contour_open = true;
                }
                let p3 = Point::new(x3 * kx, y3 * ky);
                path.curve_to(x1 * kx, y1 * ky, x2 * kx, y2 * ky, p3.x, p3.y);
                cur = p3;
            }
            DrawingCommand::SplineStart(x, y) => {
                flush_spline(&mut path, &mut spline_pts, false, &mut cur);
                if !contour_open {
                    path.move_to(cur.x, cur.y);
                    contour_open = true;
                }
                spline_pts.push(cur);
                spline_pts.push(Point::new(x * kx, y * ky));
            }
            DrawingCommand::SplinePoint(x, y) => {
                if spline_pts.is_empty() {
                    if !contour_open {
                        path.move_to(cur.x, cur.y);
                        contour_open = true;
                    }
                    spline_pts.push(cur);
                }
                spline_pts.push(Point::new(x * kx, y * ky));
            }
            DrawingCommand::SplineClose => {
                flush_spline(&mut path, &mut spline_pts, true, &mut cur);
                contour_open = false;
            }
        }
    }

    flush_spline(&mut path, &mut spline_pts, false, &mut cur);
    if contour_open {
        path.close();
    }
    path
}

#[inline]
fn bspline_eval(p0: Point, p1: Point, p2: Point) -> Point {
    Point::new(
        (p0.x + 4.0 * p1.x + p2.x) / 6.0,
        (p0.y + 4.0 * p1.y + p2.y) / 6.0,
    )
}

#[inline]
fn bspline_segment_to_bezier(p1: Point, p2: Point, p3: Point) -> (Point, Point, Point) {
    let c1 = Point::new((4.0 * p1.x + 2.0 * p2.x) / 6.0, (4.0 * p1.y + 2.0 * p2.y) / 6.0);
    let c2 = Point::new((2.0 * p1.x + 4.0 * p2.x) / 6.0, (2.0 * p1.y + 4.0 * p2.y) / 6.0);
    let end = Point::new(
        (p1.x + 4.0 * p2.x + p3.x) / 6.0,
        (p1.y + 4.0 * p2.y + p3.y) / 6.0,
    );
    (c1, c2, end)
}

// ---------------------------------------------------------------------------
// Rasterization & Blur Filters (`\blur`, `\be`)
// ---------------------------------------------------------------------------

struct AlphaMask {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl AlphaMask {
    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.data.is_empty()
    }
}

fn rasterize_fill(path: &VectorPath, scratch: &mut Scratch) -> AlphaMask {
    if path.is_empty() {
        return AlphaMask {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            data: Vec::new(),
        };
    }
    let (data, placement) = Mask::with_scratch((&path.points[..], &path.verbs[..]), scratch)
        .origin(Origin::TopLeft)
        .style(ZenoStyle::Fill(Fill::NonZero))
        .render();
    AlphaMask {
        left: placement.left,
        top: placement.top,
        width: placement.width as usize,
        height: placement.height as usize,
        data,
    }
}

/// Rasterize an outline stroke with isotropic OR anisotropic `(bord_x, bord_y)` radii.
fn rasterize_stroke(
    path: &VectorPath,
    bord_x: f32,
    bord_y: f32,
    scratch: &mut Scratch,
) -> AlphaMask {
    if path.is_empty() || (bord_x <= 0.01 && bord_y <= 0.01) {
        return AlphaMask {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            data: Vec::new(),
        };
    }

    if (bord_x - bord_y).abs() <= 0.02 {
        let mut stroke = Stroke::new(2.0 * bord_x);
        stroke.join(Join::Round).cap(Cap::Round);
        let (data, placement) = Mask::with_scratch((&path.points[..], &path.verbs[..]), scratch)
            .origin(Origin::TopLeft)
            .style(stroke)
            .render();
        return AlphaMask {
            left: placement.left,
            top: placement.top,
            width: placement.width as usize,
            height: placement.height as usize,
            data,
        };
    }

    // Anisotropic border: scale points by (1/bx, 1/by), stroke width 2.0, then scale back by (bx, by).
    let bx = bord_x.max(0.05);
    let by = bord_y.max(0.05);
    let inv_bx = 1.0 / bx;
    let inv_by = 1.0 / by;
    let scaled_pts: Vec<Point> = path
        .points
        .iter()
        .map(|p| Point::new(p.x * inv_bx, p.y * inv_by))
        .collect();
    let mut stroke = Stroke::new(2.0);
    stroke.join(Join::Round).cap(Cap::Round).scale(true);
    let (data, placement) = Mask::with_scratch((&scaled_pts[..], &path.verbs[..]), scratch)
        .origin(Origin::TopLeft)
        .style(stroke)
        .transform(Some(Transform::scale(bx, by)))
        .render();
    AlphaMask {
        left: placement.left,
        top: placement.top,
        width: placement.width as usize,
        height: placement.height as usize,
        data,
    }
}

/// Apply `\be<n>` (3x3 binomial kernel `[1,2,1]/4` horizontal + vertical, `n` passes, clamped to 127)
/// and `\blur<r>` (separable Gaussian with 2x cascade downscale for large radii).
fn apply_blur_and_be(mask: AlphaMask, blur_sigma: f32, be_passes: u8) -> AlphaMask {
    let be = be_passes.min(127) as usize;
    let sigma = blur_sigma.max(0.0);
    if mask.is_empty() || (be == 0 && sigma < 0.05) {
        return mask;
    }

    let pad_gauss = if sigma >= 0.05 {
        (sigma * 3.0).ceil() as usize
    } else {
        0
    };
    let pad = (pad_gauss + be).min(192);
    let new_w = mask.width + pad * 2;
    let new_h = mask.height + pad * 2;
    let mut buf = vec![0.0f32; new_w * new_h];

    for y in 0..mask.height {
        let dst_row = (y + pad) * new_w + pad;
        let src_row = y * mask.width;
        for x in 0..mask.width {
            buf[dst_row + x] = mask.data[src_row + x] as f32;
        }
    }

    if sigma >= 0.05 {
        buf = gaussian_blur_cascade(buf, new_w, new_h, sigma);
    }

    if be > 0 {
        let mut tmp = vec![0.0f32; new_w * new_h];
        for _ in 0..be {
            // Horizontal [1, 2, 1] / 4
            for y in 0..new_h {
                let row = y * new_w;
                for x in 0..new_w {
                    let l = if x > 0 { buf[row + x - 1] } else { 0.0 };
                    let c = buf[row + x];
                    let r = if x + 1 < new_w { buf[row + x + 1] } else { 0.0 };
                    tmp[row + x] = (l + 2.0 * c + r) * 0.25;
                }
            }
            // Vertical [1, 2, 1] / 4
            for y in 0..new_h {
                let row = y * new_w;
                for x in 0..new_w {
                    let u = if y > 0 { tmp[(y - 1) * new_w + x] } else { 0.0 };
                    let c = tmp[row + x];
                    let d = if y + 1 < new_h {
                        tmp[(y + 1) * new_w + x]
                    } else {
                        0.0
                    };
                    buf[row + x] = (u + 2.0 * c + d) * 0.25;
                }
            }
        }
    }

    let data: Vec<u8> = buf
        .into_iter()
        .map(|v| v.round().clamp(0.0, 255.0) as u8)
        .collect();

    AlphaMask {
        left: mask.left - pad as i32,
        top: mask.top - pad as i32,
        width: new_w,
        height: new_h,
        data,
    }
}

fn gaussian_blur_cascade(mut buf: Vec<f32>, w: usize, h: usize, mut sigma: f32) -> Vec<f32> {
    if w == 0 || h == 0 {
        return buf;
    }
    // Downscale pyramid for large radii (sigma > 4.0) to keep complexity O(N).
    let mut levels: Vec<(usize, usize)> = Vec::new();
    let mut cw = w;
    let mut ch = h;
    while sigma > 4.0 && cw >= 8 && ch >= 8 && levels.len() < 4 {
        levels.push((cw, ch));
        let nw = cw.div_ceil(2);
        let nh = ch.div_ceil(2);
        let mut down = vec![0.0f32; nw * nh];
        for y in 0..nh {
            let sy0 = (y * 2).min(ch - 1);
            let sy1 = (y * 2 + 1).min(ch - 1);
            for x in 0..nw {
                let sx0 = (x * 2).min(cw - 1);
                let sx1 = (x * 2 + 1).min(cw - 1);
                down[y * nw + x] = 0.25
                    * (buf[sy0 * cw + sx0]
                        + buf[sy0 * cw + sx1]
                        + buf[sy1 * cw + sx0]
                        + buf[sy1 * cw + sx1]);
            }
        }
        buf = down;
        cw = nw;
        ch = nh;
        sigma *= 0.5;
    }

    buf = separable_gaussian(&buf, cw, ch, sigma);

    // Bilinear upsample back to original resolution.
    while let Some((tw, th)) = levels.pop() {
        let mut up = vec![0.0f32; tw * th];
        for y in 0..th {
            let fy = ((y as f32) + 0.5) * 0.5 - 0.5;
            let y0 = (fy.floor() as isize).clamp(0, (ch as isize) - 1) as usize;
            let y1 = (y0 + 1).min(ch - 1);
            let wy = (fy - fy.floor()).clamp(0.0, 1.0);
            for x in 0..tw {
                let fx = ((x as f32) + 0.5) * 0.5 - 0.5;
                let x0 = (fx.floor() as isize).clamp(0, (cw as isize) - 1) as usize;
                let x1 = (x0 + 1).min(cw - 1);
                let wx = (fx - fx.floor()).clamp(0.0, 1.0);

                let v00 = buf[y0 * cw + x0];
                let v10 = buf[y0 * cw + x1];
                let v01 = buf[y1 * cw + x0];
                let v11 = buf[y1 * cw + x1];
                let top = v00 + (v10 - v00) * wx;
                let bot = v01 + (v11 - v01) * wx;
                up[y * tw + x] = top + (bot - top) * wy;
            }
        }
        buf = up;
        cw = tw;
        ch = th;
    }

    buf
}

fn separable_gaussian(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let radius = (sigma * 3.0).ceil().clamp(1.0, 64.0) as usize;
    let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
    let mut kernel = vec![0.0f32; radius * 2 + 1];
    let mut sum = 0.0f32;
    for (i, slot) in kernel.iter_mut().enumerate() {
        let d = (i as isize - radius as isize) as f32;
        let weight = (-d * d * inv_2s2).exp();
        *slot = weight;
        sum += weight;
    }
    for v in &mut kernel {
        *v /= sum;
    }

    let mut tmp = vec![0.0f32; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = 0.0f32;
            let k_start = radius.saturating_sub(x);
            let k_end = (radius + (w - 1 - x)).min(radius * 2);
            for (offset, &weight) in kernel[k_start..=k_end].iter().enumerate() {
                let sx = x + (k_start + offset) - radius;
                acc += src[row + sx] * weight;
            }
            tmp[row + x] = acc;
        }
    }

    let mut dst = vec![0.0f32; w * h];
    for y in 0..h {
        let k_start = radius.saturating_sub(y);
        let k_end = (radius + (h - 1 - y)).min(radius * 2);
        for x in 0..w {
            let mut acc = 0.0f32;
            for (offset, &weight) in kernel[k_start..=k_end].iter().enumerate() {
                let sy = y + (k_start + offset) - radius;
                acc += tmp[sy * w + x] * weight;
            }
            dst[y * w + x] = acc;
        }
    }
    dst
}

// ---------------------------------------------------------------------------
// Paragraph Construction, BiDi, HarfRust Shaping, & ASS WrapStyle 0/1/2/3
// ---------------------------------------------------------------------------

struct PreparedSpan {
    style: ResolvedSpanStyle,
    karaoke: Option<KaraokeTiming>,
}

struct PreparedDrawing {
    path: VectorPath,
    width: f32,
    ascent: f32,
    descent: f32,
}

struct Paragraph {
    /// Logical text where inline drawings are represented by U+FFFC (`\u{FFFC}`).
    text: String,
    /// Per-byte mapping into `event_spans`.
    byte_to_span: Vec<usize>,
    /// Per-byte optional mapping into `drawings` (only set for U+FFFC bytes).
    byte_to_drawing: Vec<Option<usize>>,
    drawings: Vec<PreparedDrawing>,
}

#[derive(Clone)]
struct ShapedGlyph {
    span_idx: usize,
    face: MatchedFace,
    glyph_id: u32,
    em_size_px: f32,
    x: f32,
    x_offset: f32,
    y_offset: f32,
    advance: f32,
    underline_offset: f32,
    strikeout_offset: f32,
    stroke_size: f32,
    drawing_idx: Option<(usize, usize)>,
}

struct ShapedLine {
    glyphs: Vec<ShapedGlyph>,
    width: f32,
    ascent: f32,
    line_height: f32,
}

#[allow(clippy::too_many_arguments)]
fn shape_line_range(
    para_idx: usize,
    para: &Paragraph,
    bidi_info: &BidiInfo<'_>,
    bidi_para: &unicode_bidi::ParagraphInfo,
    byte_range: std::ops::Range<usize>,
    spans: &[PreparedSpan],
    scales: RenderScales,
    fallbacks: &[String],
    resolver: &mut FontResolver<'_>,
) -> Result<ShapedLine, EncodeError> {
    let mut trimmed = byte_range.clone();
    // Trim trailing ASCII spaces on wrapped lines so alignment is centered properly.
    while trimmed.end > trimmed.start && para.text.as_bytes()[trimmed.end - 1] == b' ' {
        trimmed.end -= 1;
    }

    if trimmed.is_empty() {
        let fallback_h = spans
            .first()
            .map(|s| s.style.font_size * scales.scale_y * (s.style.scale_y / 100.0))
            .unwrap_or(24.0);
        return Ok(ShapedLine {
            glyphs: Vec::new(),
            width: 0.0,
            ascent: fallback_h * 0.8,
            line_height: fallback_h,
        });
    }

    let (levels, visual_runs) = bidi_info.visual_runs(bidi_para, trimmed.clone());
    let mut out_glyphs: Vec<ShapedGlyph> = Vec::new();
    let mut pen_x = 0.0f32;
    let mut max_ascent = 0.0f32;
    let mut max_descent = 0.0f32;

    for run in visual_runs {
        if run.is_empty() {
            continue;
        }
        let is_rtl = levels[run.start].is_rtl();

        // Split the BiDi run into uniform (span_idx, is_drawing / MatchedFace) sub-runs.
        enum SubRunKind {
            Text(MatchedFace),
            Drawing(usize),
        }
        struct SubRun {
            range: std::ops::Range<usize>,
            span_idx: usize,
            kind: SubRunKind,
        }

        let mut sub_runs: Vec<SubRun> = Vec::new();
        for (rel_i, ch) in para.text[run.clone()].char_indices() {
            let abs_i = run.start + rel_i;
            let span_idx = para.byte_to_span[abs_i];
            if let Some(d_idx) = para.byte_to_drawing[abs_i] {
                sub_runs.push(SubRun {
                    range: abs_i..abs_i + ch.len_utf8(),
                    span_idx,
                    kind: SubRunKind::Drawing(d_idx),
                });
                continue;
            }

            let st = &spans[span_idx].style;
            let preferred = resolver
                .resolve_primary(&st.font_name, st.bold, st.italic, fallbacks)
                .ok_or_else(|| {
                    EncodeError::TextError(
                        "no fonts loaded; call add_font_data() or load_system_fonts() before rendering text"
                            .to_string(),
                    )
                })?;
            let matched = resolver.resolve_for_char(ch, preferred, st.bold, st.italic, fallbacks);
            let char_end = abs_i + ch.len_utf8();

            let can_merge = match sub_runs.last() {
                Some(SubRun {
                    span_idx: prev_span,
                    kind: SubRunKind::Text(prev_face),
                    ..
                }) => *prev_span == span_idx && *prev_face == matched,
                _ => false,
            };
            if can_merge {
                sub_runs.last_mut().unwrap().range.end = char_end;
            } else {
                sub_runs.push(SubRun {
                    range: abs_i..char_end,
                    span_idx,
                    kind: SubRunKind::Text(matched),
                });
            }
        }

        // For an RTL run, visual order of sub-runs is reversed (rightmost logical sub-run first visually).
        if is_rtl {
            sub_runs.reverse();
        }

        for sub in sub_runs {
            let st = &spans[sub.span_idx].style;
            match sub.kind {
                SubRunKind::Drawing(d_idx) => {
                    let dr = &para.drawings[d_idx];
                    max_ascent = max_ascent.max(dr.ascent);
                    max_descent = max_descent.max(dr.descent);
                    out_glyphs.push(ShapedGlyph {
                        span_idx: sub.span_idx,
                        face: MatchedFace {
                            key: FontKey::Engine(FontId::dummy()),
                            faux_bold: false,
                            faux_italic: false,
                        },
                        glyph_id: 0,
                        em_size_px: 0.0,
                        x: pen_x,
                        x_offset: 0.0,
                        y_offset: 0.0,
                        advance: dr.width,
                        underline_offset: 0.0,
                        strikeout_offset: 0.0,
                        stroke_size: 0.0,
                        drawing_idx: Some((para_idx, d_idx)),
                    });
                    pen_x += dr.width;
                }
                SubRunKind::Text(face_match) => {
                    let sub_text = &para.text[sub.range.clone()];
                    let loaded = resolver.get_face(face_match.key).ok_or_else(|| {
                        EncodeError::TextError("failed to load font face".to_string())
                    })?;
                    let fref = loaded.swash_font_ref().ok_or_else(|| {
                        EncodeError::TextError("failed to parse font face".to_string())
                    })?;
                    let metrics = fref.metrics(&[]);
                    let upem = (metrics.units_per_em as f32).max(1.0);
                    let h_units = (metrics.ascent + metrics.descent).max(upem * 0.5);

                    let target_px_h = st.font_size * scales.scale_y;
                    let em_size_px = target_px_h * (upem / h_units);
                    let sy_pct = st.scale_y / 100.0;
                    let sx_pct = st.scale_x / 100.0;
                    let metrics_scale = (em_size_px / upem) * sy_pct;
                    let ascent = (metrics.ascent * metrics_scale).max(1.0);
                    let descent = (metrics.descent * metrics_scale).max(0.0);
                    let underline_offset = metrics.underline_offset * metrics_scale;
                    let strikeout_offset = metrics.strikeout_offset * metrics_scale;
                    let stroke_size = (metrics.stroke_size * metrics_scale).max(1.0);

                    max_ascent = max_ascent.max(ascent);
                    max_descent = max_descent.max(descent);

                    let mut shaper_font = ShaperFont::new(&loaded.hb_font);
                    let hb_scale = (em_size_px * 64.0).round().max(64.0) as i32;
                    shaper_font.set_scale(hb_scale);

                    let mut buf = HbBuffer::new();
                    buf.push_str(sub_text);
                    buf.set_direction(if is_rtl {
                        HbDirection::RightToLeft
                    } else {
                        HbDirection::LeftToRight
                    });
                    buf.guess_segment_properties();

                    let _ = hb_shape(&shaper_font, &mut buf, ShapeOptions::default());

                    let infos = buf.glyph_infos();
                    let positions = buf.glyph_positions();
                    let extra_spacing = st.spacing * scales.scale_x;

                    for (info, pos) in infos.iter().zip(positions.iter()) {
                        let adv = (pos.x_advance as f32 / 64.0) * sx_pct + extra_spacing;
                        let x_off = (pos.x_offset as f32 / 64.0) * sx_pct;
                        let y_off = (pos.y_offset as f32 / 64.0) * sy_pct;
                        out_glyphs.push(ShapedGlyph {
                            span_idx: sub.span_idx,
                            face: face_match,
                            glyph_id: info.glyph_id,
                            em_size_px,
                            x: pen_x,
                            x_offset: x_off,
                            y_offset: y_off,
                            advance: adv,
                            underline_offset,
                            strikeout_offset,
                            stroke_size,
                            drawing_idx: None,
                        });
                        pen_x += adv;
                    }
                }
            }
        }
    }

    let line_height = (max_ascent + max_descent).max(1.0);
    Ok(ShapedLine {
        glyphs: out_glyphs,
        width: pen_x.max(0.0),
        ascent: max_ascent,
        line_height,
    })
}

/// Wrap a single paragraph according to ASS `WrapStyle` (`0`, `1`, `2`, `3`) using UAX #14 breaks.
#[allow(clippy::too_many_arguments)]
fn wrap_paragraph(
    para_idx: usize,
    para: &Paragraph,
    spans: &[PreparedSpan],
    wrap_style: u8,
    max_width: f32,
    scales: RenderScales,
    fallbacks: &[String],
    resolver: &mut FontResolver<'_>,
) -> Result<Vec<ShapedLine>, EncodeError> {
    if para.text.is_empty() {
        let fallback_h = spans
            .first()
            .map(|s| s.style.font_size * scales.scale_y * (s.style.scale_y / 100.0))
            .unwrap_or(24.0);
        return Ok(vec![ShapedLine {
            glyphs: Vec::new(),
            width: 0.0,
            ascent: fallback_h * 0.8,
            line_height: fallback_h,
        }]);
    }

    let bidi_info = BidiInfo::new_with_data_source(&SwashBidiDataSource, &para.text, None);
    let bidi_para = bidi_info
        .paragraphs
        .first()
        .cloned()
        .unwrap_or(unicode_bidi::ParagraphInfo {
            range: 0..para.text.len(),
            level: unicode_bidi::LTR_LEVEL,
        });

    let full_line = shape_line_range(
        para_idx,
        para,
        &bidi_info,
        &bidi_para,
        0..para.text.len(),
        spans,
        scales,
        fallbacks,
        resolver,
    )?;

    // WrapStyle 2 = no automatic wrapping; or single line already fits.
    if wrap_style == 2 || full_line.width <= max_width + 0.5 {
        return Ok(vec![full_line]);
    }

    // Collect UAX #14 break opportunities.
    let mut break_offsets: Vec<usize> = vec![0];
    for (offset, opp) in linebreaks(&para.text) {
        if offset > 0
            && offset <= para.text.len()
            && matches!(opp, BreakOpportunity::Allowed | BreakOpportunity::Mandatory)
            && *break_offsets.last().unwrap() != offset
        {
            break_offsets.push(offset);
        }
    }
    if *break_offsets.last().unwrap() != para.text.len() {
        break_offsets.push(para.text.len());
    }

    let num_tokens = break_offsets.len().saturating_sub(1);
    if num_tokens <= 1 {
        return Ok(vec![full_line]);
    }

    // Measure individual tokens + trailing-trimmed width for fast wrap decisions.
    let mut token_widths = Vec::with_capacity(num_tokens);
    let mut token_trimmed_widths = Vec::with_capacity(num_tokens);
    for i in 0..num_tokens {
        let start = break_offsets[i];
        let end = break_offsets[i + 1];
        let raw_seg = &para.text[start..end];
        let trim_end = start + raw_seg.trim_end_matches(' ').len();
        let trimmed_w = if trim_end > start {
            shape_line_range(
                para_idx,
                para,
                &bidi_info,
                &bidi_para,
                start..trim_end,
                spans,
                scales,
                fallbacks,
                resolver,
            )?
            .width
        } else {
            0.0
        };
        let full_w = if end > trim_end {
            // Add width of trailing space(s)
            let space_count = end - trim_end;
            let sp_w = shape_line_range(
                para_idx,
                para,
                &bidi_info,
                &bidi_para,
                trim_end..end,
                spans,
                scales,
                fallbacks,
                resolver,
            )
            .map(|l| l.width)
            .unwrap_or(0.0);
            // shape_line_range trims trailing spaces, so estimate space width via non-space sandwich if 0.
            let actual_sp = if sp_w > 0.0 {
                sp_w
            } else {
                let st = &spans[para.byte_to_span[trim_end]].style;
                (st.font_size * scales.scale_y * 0.28 * (st.scale_x / 100.0)) * (space_count as f32)
            };
            trimmed_w + actual_sp
        } else {
            trimmed_w
        };
        token_widths.push(full_w);
        token_trimmed_widths.push(trimmed_w);
    }

    // Prefix sums of full token widths for O(1) range width estimate:
    // width(i..j) = (prefix[j-1] - prefix[i]) + token_trimmed_widths[j-1].
    let mut prefix = vec![0.0f32; num_tokens + 1];
    for i in 0..num_tokens {
        prefix[i + 1] = prefix[i] + token_widths[i];
    }
    let range_width = |i: usize, j: usize| -> f32 {
        if j <= i {
            return 0.0;
        }
        (prefix[j - 1] - prefix[i]) + token_trimmed_widths[j - 1]
    };

    // Step 1: Greedy EOL wrap (used directly for WrapStyle 1, and to find min line count K for 0/3).
    let mut greedy_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cur_start = 0usize;
    while cur_start < num_tokens {
        let mut cur_end = cur_start + 1;
        while cur_end < num_tokens {
            if range_width(cur_start, cur_end + 1) <= max_width + 0.5 {
                cur_end += 1;
            } else {
                break;
            }
        }
        greedy_ranges.push((cur_start, cur_end));
        cur_start = cur_end;
    }

    let chosen_ranges = if wrap_style == 1 || greedy_ranges.len() <= 1 || num_tokens > 128 {
        greedy_ranges
    } else {
        // Smart balanced wrapping (WrapStyle 0 = top-wider, WrapStyle 3 = bottom-wider)
        // Find partition of 0..num_tokens into `k = greedy_ranges.len()` lines that
        // keeps every line <= max_width (when possible) and minimizes imbalance with
        // directional tie-breaking.
        let k = greedy_ranges.len();
        let total_w = range_width(0, num_tokens);
        let ideal_w = total_w / (k as f32);
        let top_wider = wrap_style == 0;

        // dp[lines][end_tok] = (best_cost, prev_tok)
        let inf = f32::INFINITY;
        let mut dp = vec![vec![(inf, 0usize); num_tokens + 1]; k + 1];
        dp[0][0] = (0.0, 0);

        for l in 1..=k {
            let line_bias_weight = if top_wider {
                // Favor wider lines near the top (smaller l -> lower penalty for being wider than ideal)
                0.02 * ((k - l) as f32)
            } else {
                // WrapStyle 3: favor wider lines near the bottom
                0.02 * ((l - 1) as f32)
            };
            for end in l..=num_tokens {
                for start in (l - 1)..end {
                    let prev_cost = dp[l - 1][start].0;
                    if !prev_cost.is_finite() {
                        continue;
                    }
                    let w = range_width(start, end);
                    let overflow_pen = if w > max_width + 0.5 {
                        (w - max_width) * (w - max_width) * 1000.0 + 1e7
                    } else {
                        0.0
                    };
                    let diff = w - ideal_w;
                    // Quadratic balance cost + directional preference for top-wider vs bottom-wider
                    let dir_bias = if top_wider {
                        // Slightly reward wider top lines (`w > ideal_w` on early lines)
                        -w * line_bias_weight
                    } else {
                        // Slightly reward wider bottom lines (`w > ideal_w` on later lines)
                        -w * line_bias_weight
                    };
                    let cost = prev_cost + overflow_pen + diff * diff + dir_bias;
                    if cost < dp[l][end].0 {
                        dp[l][end] = (cost, start);
                    }
                }
            }
        }

        if dp[k][num_tokens].0.is_finite() {
            let mut ranges = vec![(0, 0); k];
            let mut end = num_tokens;
            for l in (1..=k).rev() {
                let start = dp[l][end].1;
                ranges[l - 1] = (start, end);
                end = start;
            }
            ranges
        } else {
            greedy_ranges
        }
    };

    let mut lines = Vec::with_capacity(chosen_ranges.len());
    for (tok_s, tok_e) in chosen_ranges {
        let mut b_start = break_offsets[tok_s];
        let b_end = break_offsets[tok_e];
        // Trim leading spaces introduced at wrap points
        while b_start < b_end && para.text.as_bytes()[b_start] == b' ' {
            b_start += 1;
        }
        let shaped = shape_line_range(
            para_idx,
            para,
            &bidi_info,
            &bidi_para,
            b_start..b_end,
            spans,
            scales,
            fallbacks,
            resolver,
        )?;
        lines.push(shaped);
    }

    Ok(lines)
}

// ---------------------------------------------------------------------------
// Event Layout, Collision Avoidance, & Layer Compositing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct CollisionBox {
    start_ms: u32,
    event_idx: usize,
    alignment: u8,
    block_x: f32,
    block_y: f32,
    block_w: f32,
    block_h: f32,
    extra_pad_y: f32,
    is_auto_positioned: bool,
}

struct LaidOutEvent<'a> {
    event_idx: usize,
    event: &'a TimedTextEvent,
    spans: Vec<PreparedSpan>,
    paragraphs: Vec<Paragraph>,
    lines: Vec<ShapedLine>,
    effective_clip: Option<ClipSpec>,
    fade_alpha: f32,
    alignment: u8,
    static_anchor_x: f32,
    static_anchor_y: f32,
    anchor_x: f32,
    anchor_y: f32,
    block_x: f32,
    block_y: f32,
    block_w: f32,
    block_h: f32,
    extra_pad_y: f32,
    is_auto_positioned: bool,
    rel_ms: f32,
}

impl<'a> LaidOutEvent<'a> {
    fn collision_box(&self) -> CollisionBox {
        CollisionBox {
            start_ms: self.event.start_ms,
            event_idx: self.event_idx,
            alignment: self.alignment,
            block_x: self.block_x,
            block_y: self.block_y,
            block_w: self.block_w,
            block_h: self.block_h,
            extra_pad_y: self.extra_pad_y,
            is_auto_positioned: self.is_auto_positioned,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_motion_to_anchor(
    event: &TimedTextEvent,
    rel_ms: f32,
    dur_ms: f32,
    static_ax: f32,
    static_ay: f32,
    block_w: f32,
    block_h: f32,
    alignment: u8,
    scales: RenderScales,
) -> (f32, f32) {
    let h_align = (alignment - 1) % 3;
    let v_align = (alignment - 1) / 3;

    let (mut anchor_x, mut anchor_y) = if let Some(mv_eff) = event.move_effect {
        let t1 = mv_eff.t1.map(|v| v as f32).unwrap_or(0.0);
        let t2 = mv_eff.t2.map(|v| v as f32).unwrap_or(dur_ms);
        let k = if t2 <= t1 {
            1.0
        } else {
            ((rel_ms - t1) / (t2 - t1)).clamp(0.0, 1.0)
        };
        (
            lerp(mv_eff.x1, mv_eff.x2, k) * scales.scale_x,
            lerp(mv_eff.y1, mv_eff.y2, k) * scales.scale_y,
        )
    } else {
        (static_ax, static_ay)
    };

    match event.effect {
        EventEffect::None => {}
        EventEffect::Banner {
            delay,
            left_to_right,
            ..
        } => {
            let speed = if delay > 0.0 {
                (1.0 / delay) * scales.scale_x
            } else {
                0.0
            };
            let shift = rel_ms * speed;
            let bx = if left_to_right {
                -block_w + shift
            } else {
                scales.screen_w - shift
            };
            anchor_x = match h_align {
                0 => bx,
                1 => bx + block_w * 0.5,
                _ => bx + block_w,
            };
        }
        EventEffect::ScrollUp { y1, y2, delay, .. } => {
            let bot_y = y1.max(y2) * scales.scale_y;
            let speed = if delay > 0.0 {
                (1.0 / delay) * scales.scale_y
            } else {
                0.0
            };
            let by = bot_y - rel_ms * speed;
            anchor_y = match v_align {
                0 => by + block_h,
                1 => by + block_h * 0.5,
                _ => by,
            };
        }
        EventEffect::ScrollDown { y1, y2, delay, .. } => {
            let top_y = y1.min(y2) * scales.scale_y;
            let speed = if delay > 0.0 {
                (1.0 / delay) * scales.scale_y
            } else {
                0.0
            };
            let by = top_y - block_h + rel_ms * speed;
            anchor_y = match v_align {
                0 => by + block_h,
                1 => by + block_h * 0.5,
                _ => by,
            };
        }
    }

    // Snap moving anchor coordinates to integer pixels so moving bitmaps translate
    // rigidly without subpixel shimmer and remain bit-identical to PureMove caching.
    if event.move_effect.is_some() || event.effect != EventEffect::None {
        anchor_x = anchor_x.round();
        anchor_y = anchor_y.round();
    }

    (anchor_x, anchor_y)
}

#[allow(clippy::too_many_arguments)]
fn layout_event<'a>(
    event_idx: usize,
    doc: &'a ParsedTextDocument,
    event: &'a TimedTextEvent,
    time_ms: u32,
    options: &TextRenderOptions,
    scales: RenderScales,
    apply_simple_fade: bool,
    force_full_alpha: bool,
    resolver: &mut FontResolver<'_>,
) -> Result<Option<LaidOutEvent<'a>>, EncodeError> {
    let rel_ms = time_ms.saturating_sub(event.start_ms) as f32;
    let dur_ms = event.end_ms.saturating_sub(event.start_ms).max(1) as f32;
    let fade_alpha = if force_full_alpha {
        1.0
    } else {
        compute_fade_alpha(event.fade, rel_ms, dur_ms, apply_simple_fade)
    };
    if fade_alpha <= 0.001 {
        return Ok(None);
    }

    let base_style = resolve_event_base_style(doc, event, options);
    let wrap_style = event
        .wrap_style_override
        .unwrap_or(doc.script_info.wrap_style);

    let mut effective_clip = event.clip.clone();
    let mut prepared_spans: Vec<PreparedSpan> = Vec::with_capacity(event.spans.len());

    // Build paragraphs while resolving each span's style (self-contained per span, honoring Reset).
    let mut paragraphs: Vec<Paragraph> = vec![Paragraph {
        text: String::new(),
        byte_to_span: Vec::new(),
        byte_to_drawing: Vec::new(),
        drawings: Vec::new(),
    }];

    // Track whether we have seen any text requiring fonts
    let mut has_any_visible_content = false;

    for span in &event.spans {
        if let Some(rev) = span.reveal_offset_ms {
            if (rel_ms as u32) < rev {
                continue;
            }
        }

        let mut st = ResolvedSpanStyle::from_style(base_style);
        for op in &span.overrides {
            st.apply_op(op, base_style, doc, &mut effective_clip);
        }
        for tr in &span.transforms {
            st.apply_transform(
                tr,
                rel_ms,
                dur_ms,
                base_style,
                doc,
                &mut effective_clip,
                scales.play_res_x,
                scales.play_res_y,
            );
        }

        let span_idx = prepared_spans.len();
        prepared_spans.push(PreparedSpan {
            style: st.clone(),
            karaoke: span.karaoke,
        });

        match &span.content {
            SpanContent::HardBreak => {
                paragraphs.push(Paragraph {
                    text: String::new(),
                    byte_to_span: Vec::new(),
                    byte_to_drawing: Vec::new(),
                    drawings: Vec::new(),
                });
            }
            SpanContent::SoftBreak => {
                if wrap_style == 2 {
                    paragraphs.push(Paragraph {
                        text: String::new(),
                        byte_to_span: Vec::new(),
                        byte_to_drawing: Vec::new(),
                        drawings: Vec::new(),
                    });
                } else {
                    let p = paragraphs.last_mut().unwrap();
                    p.text.push(' ');
                    p.byte_to_span.push(span_idx);
                    p.byte_to_drawing.push(None);
                }
            }
            SpanContent::Text(txt) => {
                let parts: Vec<&str> = txt.split('\n').collect();
                for (pi, part) in parts.iter().enumerate() {
                    if pi > 0 {
                        paragraphs.push(Paragraph {
                            text: String::new(),
                            byte_to_span: Vec::new(),
                            byte_to_drawing: Vec::new(),
                            drawings: Vec::new(),
                        });
                    }
                    if !part.is_empty() {
                        if resolver.total_face_count() == 0 {
                            return Err(EncodeError::TextError(
                                "no fonts loaded; call add_font_data() or load_system_fonts() before rendering text"
                                    .to_string(),
                            ));
                        }
                        has_any_visible_content = true;
                        let p = paragraphs.last_mut().unwrap();
                        p.text.push_str(part);
                        p.byte_to_span
                            .extend(std::iter::repeat_n(span_idx, part.len()));
                        p.byte_to_drawing
                            .extend(std::iter::repeat_n(None, part.len()));
                    }
                }
            }
            SpanContent::Drawing { scale, commands } => {
                let sx = scales.scale_x * (st.scale_x / 100.0);
                let sy = scales.scale_y * (st.scale_y / 100.0);
                let mut path = build_drawing_path(commands, *scale, sx, sy);
                if !path.is_empty() {
                    has_any_visible_content = true;
                    let (min_x, min_y, max_x, max_y) =
                        path.bounds().unwrap_or((0.0, 0.0, 0.0, 0.0));
                    // Shift drawing horizontally to start at 0 relative to pen_x,
                    // and vertically apply `\pbo` baseline offset.
                    let width = (max_x - min_x).max(0.0);
                    let pbo_px = st.pbo * scales.scale_y;
                    path.translate(-min_x, -min_y - (max_y - min_y) + pbo_px);
                    let ascent = ((max_y - min_y) - pbo_px).max(0.0);
                    let descent = pbo_px.max(0.0);

                    let p = paragraphs.last_mut().unwrap();
                    let d_idx = p.drawings.len();
                    p.drawings.push(PreparedDrawing {
                        path,
                        width,
                        ascent,
                        descent,
                    });
                    let obj_char = '\u{FFFC}';
                    let len = obj_char.len_utf8();
                    p.text.push(obj_char);
                    p.byte_to_span.extend(std::iter::repeat_n(span_idx, len));
                    p.byte_to_drawing
                        .extend(std::iter::repeat_n(Some(d_idx), len));
                }
            }
        }
    }

    if !has_any_visible_content {
        return Ok(None);
    }

    let alignment = event
        .alignment_override
        .unwrap_or(base_style.alignment)
        .clamp(1, 9);
    let h_align = (alignment - 1) % 3;
    let v_align = (alignment - 1) / 3;

    let ml = (if event.margin_l > 0.0 {
        event.margin_l
    } else {
        base_style.margin_l
    }) * scales.scale_x;
    let mr = (if event.margin_r > 0.0 {
        event.margin_r
    } else {
        base_style.margin_r
    }) * scales.scale_x;
    let mv = (if event.margin_v > 0.0 {
        event.margin_v
    } else {
        base_style.margin_v
    }) * scales.scale_y;

    let max_width = if let Some(vtt) = event.vtt_box {
        (scales.screen_w * vtt.size_fraction.clamp(0.05, 1.0)).max(1.0)
    } else {
        (scales.screen_w - ml - mr).max(1.0)
    };

    // Effective wrap style: Banner scrolls horizontally on a single line.
    let eff_wrap_style = if matches!(event.effect, EventEffect::Banner { .. }) {
        2
    } else {
        wrap_style
    };

    let mut lines: Vec<ShapedLine> = Vec::new();
    for (p_idx, para) in paragraphs.iter().enumerate() {
        let mut wrapped = wrap_paragraph(
            p_idx,
            para,
            &prepared_spans,
            eff_wrap_style,
            max_width,
            scales,
            &options.fallback_font_families,
            resolver,
        )?;
        lines.append(&mut wrapped);
    }

    let block_w = lines.iter().map(|l| l.width).fold(0.0f32, f32::max);
    let block_h: f32 = lines.iter().map(|l| l.line_height).sum();

    let mut is_auto_positioned = false;
    let (static_anchor_x, static_anchor_y) = if event.move_effect.is_some() {
        (0.0, 0.0)
    } else if let Some((px, py)) = event.pos {
        (px * scales.scale_x, py * scales.scale_y)
    } else if let Some(vtt) = event.vtt_box {
        let pos_frac = vtt.position_fraction.unwrap_or(match h_align {
            0 => 0.0,
            1 => 0.5,
            _ => 1.0,
        });
        let ax = scales.screen_w * pos_frac.clamp(0.0, 1.0);
        let ay = match vtt.line_fraction {
            Some(lf) => {
                // Map WebVTT line percentage `0%..100%` cleanly onto `[0, screen_h - block_h]`,
                // then convert back to alignment anchor `ay` so `block_y` stays exact.
                let target_top = lf.clamp(0.0, 1.0) * (scales.screen_h - block_h).max(0.0);
                match v_align {
                    0 => target_top + block_h,
                    1 => target_top + block_h * 0.5,
                    _ => target_top,
                }
            }
            None => {
                is_auto_positioned = event.effect == EventEffect::None;
                match v_align {
                    0 => scales.screen_h - mv,
                    1 => scales.screen_h * 0.5,
                    _ => mv,
                }
            }
        };
        (ax, ay)
    } else {
        is_auto_positioned = event.effect == EventEffect::None;
        let ax = match h_align {
            0 => ml,
            1 => ml + (scales.screen_w - ml - mr) * 0.5,
            _ => scales.screen_w - mr,
        };
        let ay = match v_align {
            0 => scales.screen_h - mv,
            1 => scales.screen_h * 0.5,
            _ => mv,
        };
        (ax, ay)
    };

    let (anchor_x, anchor_y) = apply_motion_to_anchor(
        event,
        rel_ms,
        dur_ms,
        static_anchor_x,
        static_anchor_y,
        block_w,
        block_h,
        alignment,
        scales,
    );

    let block_x = match h_align {
        0 => anchor_x,
        1 => anchor_x - block_w * 0.5,
        _ => anchor_x - block_w,
    };
    let block_y = match v_align {
        0 => anchor_y - block_h,
        1 => anchor_y - block_h * 0.5,
        _ => anchor_y,
    };

    let extra_pad_y = prepared_spans
        .iter()
        .map(|s| s.style.outline_y * scales.border_scale_y + s.style.shadow_y.abs() * scales.border_scale_y)
        .fold(0.0f32, f32::max);

    Ok(Some(LaidOutEvent {
        event_idx,
        event,
        spans: prepared_spans,
        paragraphs,
        lines,
        effective_clip,
        fade_alpha,
        alignment,
        static_anchor_x,
        static_anchor_y,
        anchor_x,
        anchor_y,
        block_x,
        block_y,
        block_w,
        block_h,
        extra_pad_y,
        is_auto_positioned,
        rel_ms,
    }))
}

fn compute_collision_dys(
    boxes: &[CollisionBox],
    collisions_reverse: bool,
    screen_h: f32,
) -> Vec<f32> {
    let mut dys = vec![0.0f32; boxes.len()];
    let mut order: Vec<usize> = (0..boxes.len())
        .filter(|&i| boxes[i].is_auto_positioned)
        .collect();
    if order.len() <= 1 {
        return dys;
    }
    order.sort_by(|&a, &b| {
        let key_a = (boxes[a].start_ms, boxes[a].event_idx);
        let key_b = (boxes[b].start_ms, boxes[b].event_idx);
        if collisions_reverse {
            key_b.cmp(&key_a)
        } else {
            key_a.cmp(&key_b)
        }
    });

    // Track placed bounding boxes: (x1, y1, x2, y2).
    let mut placed: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(order.len());
    let gap = 4.0f32;

    for idx in order {
        let bx = boxes[idx];
        let v_align = (bx.alignment - 1) / 3; // 0 = bottom, 1 = middle, 2 = top
        let pad = bx.extra_pad_y;
        let x1 = bx.block_x;
        let x2 = bx.block_x + bx.block_w.max(1.0);
        let mut y1 = bx.block_y - pad;
        let mut y2 = bx.block_y + bx.block_h + pad;
        let h = y2 - y1;

        let push_up = v_align == 0; // bottom-aligned stacks upward; top/mid stack downward

        // Shift until no overlap with any already-placed box
        let mut guard = 0;
        while guard < 64 {
            guard += 1;
            let mut collided = None;
            for &(px1, py1, px2, py2) in &placed {
                let horiz_overlap = x1 < px2 && px1 < x2;
                let vert_overlap = y1 < py2 && py1 < y2;
                if horiz_overlap && vert_overlap {
                    collided = Some((py1, py2));
                    break;
                }
            }
            let Some((py1, py2)) = collided else {
                break;
            };
            if push_up {
                y2 = py1 - gap;
                y1 = y2 - h;
                if y1 < 0.0 {
                    y1 = 0.0;
                    y2 = h;
                    break;
                }
            } else {
                y1 = py2 + gap;
                y2 = y1 + h;
                if y2 > screen_h {
                    y2 = screen_h;
                    y1 = (screen_h - h).max(0.0);
                    break;
                }
            }
        }

        let new_block_y = y1 + pad;
        let dy = new_block_y - bx.block_y;
        if dy.abs() > 1e-3 {
            dys[idx] = dy;
        }
        placed.push((x1, y1, x2, y2));
    }

    dys
}

/// Resolve vertical stacking for simultaneous non-`\pos` events sharing alignment zones.
fn resolve_collisions(events: &mut [LaidOutEvent<'_>], collisions_reverse: bool, screen_h: f32) {
    let boxes: Vec<CollisionBox> = events.iter().map(|e| e.collision_box()).collect();
    let dys = compute_collision_dys(&boxes, collisions_reverse, screen_h);
    for (ev, dy) in events.iter_mut().zip(dys) {
        if dy.abs() > 1e-3 {
            ev.block_y += dy;
            ev.anchor_y += dy;
        }
    }
}

struct SpanGeometry {
    span_idx: usize,
    path: VectorPath,
    min_x: f32,
    max_x: f32,
}

struct ColorPiece {
    mask: AlphaMask,
    color: [u8; 4],
    /// Optional horizontal karaoke wipe: `(split_x_screen, secondary_rgba)`.
    karaoke_wipe: Option<(f32, [u8; 4])>,
}

struct UnclampedBitmap {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

enum UnclampedRasterResult {
    Empty,
    TooLarge,
    Bitmap(UnclampedBitmap),
}

fn trim_rgba_signed(
    left: i32,
    top: i32,
    w: usize,
    h: usize,
    rgba: Vec<u8>,
) -> Option<UnclampedBitmap> {
    if w == 0 || h == 0 {
        return None;
    }
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..h {
        let row = &rgba[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            if row[x * 4 + 3] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return None;
    }
    if min_x == 0 && min_y == 0 && max_x + 1 == w && max_y + 1 == h {
        return Some(UnclampedBitmap {
            left,
            top,
            width: w,
            height: h,
            rgba,
        });
    }
    let nw = max_x - min_x + 1;
    let nh = max_y - min_y + 1;
    let mut out = Vec::with_capacity(nw * nh * 4);
    for y in min_y..=max_y {
        let start = (y * w + min_x) * 4;
        out.extend_from_slice(&rgba[start..start + nw * 4]);
    }
    Some(UnclampedBitmap {
        left: left + min_x as i32,
        top: top + min_y as i32,
        width: nw,
        height: nh,
        rgba: out,
    })
}

fn build_event_pieces(
    ev: &LaidOutEvent<'_>,
    scales: RenderScales,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> (Vec<ColorPiece>, Vec<ColorPiece>, Vec<ColorPiece>) {
    let h_align = (ev.alignment - 1) % 3;
    let (org_x, org_y) = match ev.event.origin {
        Some((ox, oy)) => (ox * scales.scale_x, oy * scales.scale_y),
        None => (ev.anchor_x, ev.anchor_y),
    };

    // Collect transformed paths grouped per span (preserving order & karaoke horizontal extents).
    let mut span_geoms: Vec<SpanGeometry> = Vec::new();
    let mut span_geom_map: HashMap<usize, usize> = HashMap::new();
    let mut line_boxes: Vec<(f32, f32, f32, f32, usize)> = Vec::new(); // (x1, y1, x2, y2, sample_span_idx)

    let mut cur_y = ev.block_y;
    for line in &ev.lines {
        let line_x = match h_align {
            0 => ev.anchor_x,
            1 => ev.anchor_x - line.width * 0.5,
            _ => ev.anchor_x - line.width,
        };
        let baseline_y = cur_y + line.ascent;

        if let Some(first_g) = line.glyphs.first() {
            line_boxes.push((
                line_x,
                cur_y,
                line_x + line.width,
                cur_y + line.line_height,
                first_g.span_idx,
            ));
        }

        // Track underline/strikeout horizontal spans on this line.
        let mut deco_span_start: Option<(usize, f32, f32, f32, f32, f32)> = None; // (span_idx, x1, x2, ul_off, so_off, thick)

        let flush_deco = |deco: &mut Option<(usize, f32, f32, f32, f32, f32)>,
                          spans: &[PreparedSpan],
                          span_geoms: &mut Vec<SpanGeometry>,
                          span_geom_map: &mut HashMap<usize, usize>| {
            let Some((s_idx, x1, x2, ul_off, so_off, thick)) = deco.take() else {
                return;
            };
            if x2 <= x1 {
                return;
            }
            let st = &spans[s_idx].style;
            let mut raw = VectorPath::default();
            if st.underline {
                let uy = baseline_y - ul_off;
                raw.push_rect(x1, uy, x2 - x1, thick);
            }
            if st.strikeout {
                let sy = baseline_y - so_off;
                raw.push_rect(x1, sy, x2 - x1, thick);
            }
            if !raw.is_empty() {
                let g_idx = *span_geom_map.entry(s_idx).or_insert_with(|| {
                    let i = span_geoms.len();
                    span_geoms.push(SpanGeometry {
                        span_idx: s_idx,
                        path: VectorPath::default(),
                        min_x: f32::INFINITY,
                        max_x: f32::NEG_INFINITY,
                    });
                    i
                });
                span_geoms[g_idx].path.append_transformed_3d(
                    &raw,
                    org_x,
                    org_y,
                    st.rotate_x,
                    st.rotate_y,
                    st.rotate_z,
                    st.shear_x,
                    st.shear_y,
                    scales.perspective_dist,
                );
            }
        };

        for glyph in &line.glyphs {
            let st = &ev.spans[glyph.span_idx].style;
            let gx = line_x + glyph.x + glyph.x_offset;
            let gy = baseline_y - glyph.y_offset;

            // Update underline/strikeout tracking
            if st.underline || st.strikeout {
                let g_end = line_x + glyph.x + glyph.advance;
                match &mut deco_span_start {
                    Some((prev_s, _, end_x, _, _, _)) if *prev_s == glyph.span_idx => {
                        *end_x = g_end;
                    }
                    _ => {
                        flush_deco(
                            &mut deco_span_start,
                            &ev.spans,
                            &mut span_geoms,
                            &mut span_geom_map,
                        );
                        deco_span_start = Some((
                            glyph.span_idx,
                            line_x + glyph.x,
                            g_end,
                            glyph.underline_offset,
                            glyph.strikeout_offset,
                            glyph.stroke_size,
                        ));
                    }
                }
            } else {
                flush_deco(
                    &mut deco_span_start,
                    &ev.spans,
                    &mut span_geoms,
                    &mut span_geom_map,
                );
            }

            let mut raw_path = VectorPath::default();

            if let Some((p_idx, d_idx)) = glyph.drawing_idx {
                if let Some(dr) = ev
                    .paragraphs
                    .get(p_idx)
                    .and_then(|p| p.drawings.get(d_idx))
                {
                    raw_path = dr.path.clone();
                    raw_path.translate(gx, gy);
                }
            } else if glyph.glyph_id <= u16::MAX as u32 {
                if let Some(loaded) = resolver.get_face(glyph.face.key) {
                    if let Some(fref) = loaded.swash_font_ref() {
                        let mut scaler = scale_ctx
                            .builder(fref)
                            .size(glyph.em_size_px)
                            .hint(false)
                            .build();
                        if let Some(mut outline) = scaler.scale_outline(glyph.glyph_id as u16) {
                            if glyph.face.faux_bold {
                                let strength = (glyph.em_size_px * 0.025).max(0.5);
                                outline.embolden(strength, strength);
                            }
                            let sx_pct = st.scale_x / 100.0;
                            let sy_pct = st.scale_y / 100.0;
                            let italic_skew = if glyph.face.faux_italic { 0.2125 } else { 0.0 };

                            raw_path.points.reserve(outline.points().len());
                            raw_path.verbs.extend_from_slice(outline.verbs());
                            for &pt in outline.points() {
                                // swash outline is Y-up; convert to screen Y-down around baseline (gx, gy).
                                let ux = pt.x + pt.y * italic_skew;
                                let uy = pt.y;
                                raw_path
                                    .points
                                    .push(Point::new(gx + ux * sx_pct, gy - uy * sy_pct));
                            }
                        }
                    }
                }
            }

            let g_idx = *span_geom_map.entry(glyph.span_idx).or_insert_with(|| {
                let i = span_geoms.len();
                span_geoms.push(SpanGeometry {
                    span_idx: glyph.span_idx,
                    path: VectorPath::default(),
                    min_x: f32::INFINITY,
                    max_x: f32::NEG_INFINITY,
                });
                i
            });
            span_geoms[g_idx].min_x = span_geoms[g_idx].min_x.min(line_x + glyph.x);
            span_geoms[g_idx].max_x = span_geoms[g_idx].max_x.max(line_x + glyph.x + glyph.advance);

            if !raw_path.is_empty() {
                span_geoms[g_idx].path.append_transformed_3d(
                    &raw_path,
                    org_x,
                    org_y,
                    st.rotate_x,
                    st.rotate_y,
                    st.rotate_z,
                    st.shear_x,
                    st.shear_y,
                    scales.perspective_dist,
                );
            }
        }

        flush_deco(
            &mut deco_span_start,
            &ev.spans,
            &mut span_geoms,
            &mut span_geom_map,
        );
        cur_y += line.line_height;
    }

    // Build per-layer rasterized pieces and compute tight bounding box on screen.
    let mut shadow_pieces: Vec<ColorPiece> = Vec::new();
    let mut outline_pieces: Vec<ColorPiece> = Vec::new();
    let mut fill_pieces: Vec<ColorPiece> = Vec::new();

    // Check if event uses BorderStyle::OpaqueBox / OpaqueBoxNoShadow.
    let first_border_style = ev
        .spans
        .first()
        .map(|s| s.style.border_style)
        .unwrap_or(BorderStyle::OutlineAndShadow);

    if matches!(
        first_border_style,
        BorderStyle::OpaqueBox | BorderStyle::OpaqueBoxNoShadow
    ) && !line_boxes.is_empty()
    {
        let st = &ev.spans[line_boxes[0].4].style;
        let bx = st.outline_x * scales.border_scale_x;
        let by = st.outline_y * scales.border_scale_y;
        let sx = st.shadow_x * scales.border_scale_x;
        let sy = st.shadow_y * scales.border_scale_y;
        let sigma = st.blur * scales.blur_scale * 0.849_321_8;

        let mut box_path = VectorPath::default();
        if first_border_style == BorderStyle::OpaqueBoxNoShadow {
            // Single box behind the entire event.
            let min_x = line_boxes.iter().map(|b| b.0).fold(f32::INFINITY, f32::min);
            let min_y = line_boxes.iter().map(|b| b.1).fold(f32::INFINITY, f32::min);
            let max_x = line_boxes
                .iter()
                .map(|b| b.2)
                .fold(f32::NEG_INFINITY, f32::max);
            let max_y = line_boxes
                .iter()
                .map(|b| b.3)
                .fold(f32::NEG_INFINITY, f32::max);
            box_path.push_rect(
                min_x - bx,
                min_y - by,
                (max_x - min_x) + 2.0 * bx,
                (max_y - min_y) + 2.0 * by,
            );
        } else {
            // Per-line opaque box padded by outline.
            for &(x1, y1, x2, y2, _) in &line_boxes {
                box_path.push_rect(x1 - bx, y1 - by, (x2 - x1) + 2.0 * bx, (y2 - y1) + 2.0 * by);
            }
        }

        let mut transformed_box = VectorPath::default();
        transformed_box.append_transformed_3d(
            &box_path,
            org_x,
            org_y,
            st.rotate_x,
            st.rotate_y,
            st.rotate_z,
            st.shear_x,
            st.shear_y,
            scales.perspective_dist,
        );

        let box_mask = apply_blur_and_be(rasterize_fill(&transformed_box, scratch), sigma, st.blur_edges);
        if !box_mask.is_empty() {
            if first_border_style == BorderStyle::OpaqueBox
                && (sx.abs() > 0.01 || sy.abs() > 0.01)
                && st.back_color[3] > 0.5
            {
                let shad_mask = AlphaMask {
                    left: box_mask.left + sx.round() as i32,
                    top: box_mask.top + sy.round() as i32,
                    width: box_mask.width,
                    height: box_mask.height,
                    data: box_mask.data.clone(),
                };
                shadow_pieces.push(ColorPiece {
                    mask: shad_mask,
                    color: f32_to_rgba(st.back_color),
                    karaoke_wipe: None,
                });
            }
            let box_color = if first_border_style == BorderStyle::OpaqueBoxNoShadow {
                f32_to_rgba(st.back_color)
            } else {
                f32_to_rgba(st.outline_color)
            };
            if box_color[3] > 0 {
                outline_pieces.push(ColorPiece {
                    mask: box_mask,
                    color: box_color,
                    karaoke_wipe: None,
                });
            }
        }
    }

    // Rasterize each span geometry (fill, outline, shadow).
    for geom in &span_geoms {
        if geom.path.is_empty() {
            continue;
        }
        let prepared = &ev.spans[geom.span_idx];
        let st = &prepared.style;
        let sigma = st.blur * scales.blur_scale * 0.849_321_8;
        let bx = st.outline_x * scales.border_scale_x;
        let by = st.outline_y * scales.border_scale_y;
        let sx = st.shadow_x * scales.border_scale_x;
        let sy = st.shadow_y * scales.border_scale_y;

        // Evaluate karaoke state for this span at `ev.rel_ms`.
        let mut fill_rgba = f32_to_rgba(st.primary_color);
        let mut karaoke_wipe: Option<(f32, [u8; 4])> = None;
        let mut ko_hide_outline = false;

        if let Some(k) = prepared.karaoke {
            let ks = k.start_offset_ms as f32;
            let kd = k.duration_ms as f32;
            match k.kind {
                KaraokeKind::Instant => {
                    if ev.rel_ms < ks {
                        fill_rgba = f32_to_rgba(st.secondary_color);
                    }
                }
                KaraokeKind::Outline => {
                    if ev.rel_ms < ks {
                        ko_hide_outline = true;
                    }
                }
                KaraokeKind::Fill => {
                    if ev.rel_ms <= ks {
                        fill_rgba = f32_to_rgba(st.secondary_color);
                    } else if kd > 0.0 && ev.rel_ms < ks + kd {
                        let frac = ((ev.rel_ms - ks) / kd).clamp(0.0, 1.0);
                        let (lo_x, hi_x) = if geom.min_x.is_finite() && geom.max_x > geom.min_x {
                            (geom.min_x, geom.max_x)
                        } else if let Some((b0, _, b1, _)) = geom.path.bounds() {
                            (b0, b1)
                        } else {
                            (0.0, 0.0)
                        };
                        let split_x = lo_x + frac * (hi_x - lo_x);
                        karaoke_wipe = Some((split_x, f32_to_rgba(st.secondary_color)));
                    }
                }
            }
        }

        let fill_raw = rasterize_fill(&geom.path, scratch);
        let fill_blurred = apply_blur_and_be(fill_raw, sigma, st.blur_edges);

        let want_outline = st.border_style == BorderStyle::OutlineAndShadow
            && !ko_hide_outline
            && (bx > 0.01 || by > 0.01);

        let outline_blurred = if want_outline {
            let stroke_raw = rasterize_stroke(&geom.path, bx, by, scratch);
            Some(apply_blur_and_be(stroke_raw, sigma, st.blur_edges))
        } else {
            None
        };

        // Shadow layer (BorderStyle::OutlineAndShadow)
        let want_shadow = st.border_style == BorderStyle::OutlineAndShadow
            && (sx.abs() > 0.01 || sy.abs() > 0.01)
            && st.back_color[3] > 0.5;
        if want_shadow {
            // In libass, shadow is cast by the union of fill and outline (or just fill if no outline).
            let shad_src = match &outline_blurred {
                Some(om) if !om.is_empty() => union_masks(&fill_blurred, om),
                _ => AlphaMask {
                    left: fill_blurred.left,
                    top: fill_blurred.top,
                    width: fill_blurred.width,
                    height: fill_blurred.height,
                    data: fill_blurred.data.clone(),
                },
            };
            if !shad_src.is_empty() {
                shadow_pieces.push(ColorPiece {
                    mask: AlphaMask {
                        left: shad_src.left + sx.round() as i32,
                        top: shad_src.top + sy.round() as i32,
                        width: shad_src.width,
                        height: shad_src.height,
                        data: shad_src.data,
                    },
                    color: f32_to_rgba(st.back_color),
                    karaoke_wipe: None,
                });
            }
        }

        let outline_rgba = f32_to_rgba(st.outline_color);
        if let Some(mut om) = outline_blurred {
            if !om.is_empty() && outline_rgba[3] > 0 {
                // Avoid outline bleed-through behind semi-transparent primary fill (`bm_o = max(0, bm_o - bm_g)`).
                let primary_semi = fill_rgba[3] < 255
                    || karaoke_wipe.is_some_and(|(_, sec)| sec[3] < 255);
                if primary_semi && !fill_blurred.is_empty() {
                    subtract_mask_in_place(&mut om, &fill_blurred);
                }
                outline_pieces.push(ColorPiece {
                    mask: om,
                    color: outline_rgba,
                    karaoke_wipe: None,
                });
            }
        }

        if !fill_blurred.is_empty()
            && (fill_rgba[3] > 0 || karaoke_wipe.is_some_and(|(_, sec)| sec[3] > 0))
        {
            fill_pieces.push(ColorPiece {
                mask: fill_blurred,
                color: fill_rgba,
                karaoke_wipe,
            });
        }
    }

    (shadow_pieces, outline_pieces, fill_pieces)
}

fn rasterize_event_clamped(
    ev: &LaidOutEvent<'_>,
    scales: RenderScales,
    skip_clip: bool,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> Result<Option<EncodeRegion>, EncodeError> {
    let (shadow_pieces, outline_pieces, fill_pieces) =
        build_event_pieces(ev, scales, resolver, scale_ctx, scratch);

    // Determine screen-clamped bounding box covering all layers.
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for piece in shadow_pieces
        .iter()
        .chain(outline_pieces.iter())
        .chain(fill_pieces.iter())
    {
        if piece.mask.is_empty() {
            continue;
        }
        min_x = min_x.min(piece.mask.left);
        min_y = min_y.min(piece.mask.top);
        max_x = max_x.max(piece.mask.left + piece.mask.width as i32);
        max_y = max_y.max(piece.mask.top + piece.mask.height as i32);
    }

    let sw = scales.screen_w as i32;
    let sh = scales.screen_h as i32;
    min_x = min_x.clamp(0, sw);
    min_y = min_y.clamp(0, sh);
    max_x = max_x.clamp(0, sw);
    max_y = max_y.clamp(0, sh);

    if min_x >= max_x || min_y >= max_y {
        return Ok(None);
    }

    let cw = (max_x - min_x) as usize;
    let ch = (max_y - min_y) as usize;
    let mut rgba = vec![0u8; cw * ch * 4];

    // Composite strictly in libass layer order: Shadow -> Outline -> Fill.
    for piece in shadow_pieces
        .iter()
        .chain(outline_pieces.iter())
        .chain(fill_pieces.iter())
    {
        blit_piece(&mut rgba, min_x, min_y, cw, ch, piece);
    }

    // Apply global event fade alpha (`\fad` / `\fade`).
    if ev.fade_alpha < 0.999 {
        for px in rgba.chunks_exact_mut(4) {
            if px[3] != 0 {
                px[3] = ((px[3] as f32) * ev.fade_alpha).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    // Apply `EventEffect` clip & edge fadeaway (`Banner`, `ScrollUp`, `ScrollDown`).
    apply_event_effect_mask(&mut rgba, min_x, min_y, cw, ch, ev.event.effect, scales);

    // Apply rectangular or vector `\clip` / `\iclip`.
    if !skip_clip {
        if let Some(clip) = &ev.effective_clip {
            apply_clip_mask(&mut rgba, min_x, min_y, cw, ch, clip, scales, scratch);
        }
    }

    let region = EncodeRegion::from_rgba(min_x as u16, min_y as u16, cw as u16, ch as u16, rgba);
    Ok(region.trim_transparent())
}

fn rasterize_event(
    ev: &LaidOutEvent<'_>,
    scales: RenderScales,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> Result<Option<EncodeRegion>, EncodeError> {
    rasterize_event_clamped(ev, scales, false, resolver, scale_ctx, scratch)
}

fn rasterize_event_unclamped(
    ev: &LaidOutEvent<'_>,
    scales: RenderScales,
    max_pixels: usize,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> UnclampedRasterResult {
    let (shadow_pieces, outline_pieces, fill_pieces) =
        build_event_pieces(ev, scales, resolver, scale_ctx, scratch);

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for piece in shadow_pieces
        .iter()
        .chain(outline_pieces.iter())
        .chain(fill_pieces.iter())
    {
        if piece.mask.is_empty() {
            continue;
        }
        min_x = min_x.min(piece.mask.left);
        min_y = min_y.min(piece.mask.top);
        max_x = max_x.max(piece.mask.left + piece.mask.width as i32);
        max_y = max_y.max(piece.mask.top + piece.mask.height as i32);
    }

    if min_x >= max_x || min_y >= max_y {
        return UnclampedRasterResult::Empty;
    }

    let cw = (max_x - min_x) as usize;
    let ch = (max_y - min_y) as usize;
    if cw.saturating_mul(ch) > max_pixels {
        return UnclampedRasterResult::TooLarge;
    }

    let mut rgba = vec![0u8; cw * ch * 4];
    for piece in shadow_pieces
        .iter()
        .chain(outline_pieces.iter())
        .chain(fill_pieces.iter())
    {
        blit_piece(&mut rgba, min_x, min_y, cw, ch, piece);
    }

    match trim_rgba_signed(min_x, min_y, cw, ch, rgba) {
        Some(bmp) => UnclampedRasterResult::Bitmap(bmp),
        None => UnclampedRasterResult::Empty,
    }
}

fn union_masks(a: &AlphaMask, b: &AlphaMask) -> AlphaMask {
    if a.is_empty() {
        return AlphaMask {
            left: b.left,
            top: b.top,
            width: b.width,
            height: b.height,
            data: b.data.clone(),
        };
    }
    if b.is_empty() {
        return AlphaMask {
            left: a.left,
            top: a.top,
            width: a.width,
            height: a.height,
            data: a.data.clone(),
        };
    }
    let left = a.left.min(b.left);
    let top = a.top.min(b.top);
    let right = (a.left + a.width as i32).max(b.left + b.width as i32);
    let bottom = (a.top + a.height as i32).max(b.top + b.height as i32);
    let w = (right - left) as usize;
    let h = (bottom - top) as usize;
    let mut data = vec![0u8; w * h];
    for m in [a, b] {
        let ox = (m.left - left) as usize;
        let oy = (m.top - top) as usize;
        for y in 0..m.height {
            let dst_row = (oy + y) * w + ox;
            let src_row = y * m.width;
            for x in 0..m.width {
                let d = &mut data[dst_row + x];
                *d = (*d).max(m.data[src_row + x]);
            }
        }
    }
    AlphaMask {
        left,
        top,
        width: w,
        height: h,
        data,
    }
}

fn subtract_mask_in_place(dst: &mut AlphaMask, sub: &AlphaMask) {
    let x0 = dst.left.max(sub.left);
    let y0 = dst.top.max(sub.top);
    let x1 = (dst.left + dst.width as i32).min(sub.left + sub.width as i32);
    let y1 = (dst.top + dst.height as i32).min(sub.top + sub.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for sy in y0..y1 {
        let dy = (sy - dst.top) as usize;
        let by = (sy - sub.top) as usize;
        for sx in x0..x1 {
            let dx = (sx - dst.left) as usize;
            let bx = (sx - sub.left) as usize;
            let d = &mut dst.data[dy * dst.width + dx];
            *d = d.saturating_sub(sub.data[by * sub.width + bx]);
        }
    }
}

fn blit_piece(
    canvas: &mut [u8],
    cx: i32,
    cy: i32,
    cw: usize,
    ch: usize,
    piece: &ColorPiece,
) {
    let mask = &piece.mask;
    if mask.is_empty() {
        return;
    }
    let x0 = cx.max(mask.left);
    let y0 = cy.max(mask.top);
    let x1 = (cx + cw as i32).min(mask.left + mask.width as i32);
    let y1 = (cy + ch as i32).min(mask.top + mask.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let primary = piece.color;
    let wipe = piece.karaoke_wipe;

    for sy in y0..y1 {
        let dy = (sy - cy) as usize;
        let my = (sy - mask.top) as usize;
        for sx in x0..x1 {
            let cov = mask.data[my * mask.width + (sx - mask.left) as usize];
            if cov == 0 {
                continue;
            }
            let color = match wipe {
                None => primary,
                Some((split_x, secondary)) => {
                    let px_f = sx as f32 + 0.5;
                    if px_f <= split_x - 0.5 {
                        primary
                    } else if px_f >= split_x + 0.5 {
                        secondary
                    } else {
                        let t = (px_f - (split_x - 0.5)).clamp(0.0, 1.0);
                        [
                            lerp(primary[0] as f32, secondary[0] as f32, t).round() as u8,
                            lerp(primary[1] as f32, secondary[1] as f32, t).round() as u8,
                            lerp(primary[2] as f32, secondary[2] as f32, t).round() as u8,
                            lerp(primary[3] as f32, secondary[3] as f32, t).round() as u8,
                        ]
                    }
                }
            };
            let eff_a = ((color[3] as u32 * cov as u32 + 127) / 255) as u8;
            if eff_a == 0 {
                continue;
            }
            let dx = (sx - cx) as usize;
            let off = (dy * cw + dx) * 4;
            let mut dst = [
                canvas[off],
                canvas[off + 1],
                canvas[off + 2],
                canvas[off + 3],
            ];
            blend_rgba_pixel(&mut dst, [color[0], color[1], color[2], eff_a]);
            canvas[off..off + 4].copy_from_slice(&dst);
        }
    }
}

fn apply_event_effect_mask(
    rgba: &mut [u8],
    cx: i32,
    cy: i32,
    cw: usize,
    ch: usize,
    effect: EventEffect,
    scales: RenderScales,
) {
    match effect {
        EventEffect::None => {}
        EventEffect::Banner { fadeaway_width, .. } => {
            let fw = fadeaway_width * scales.scale_x;
            if fw <= 0.5 {
                return;
            }
            for y in 0..ch {
                for x in 0..cw {
                    let sx = (cx + x as i32) as f32 + 0.5;
                    let left_f = (sx / fw).clamp(0.0, 1.0);
                    let right_f = ((scales.screen_w - sx) / fw).clamp(0.0, 1.0);
                    let f = left_f.min(right_f);
                    if f < 0.999 {
                        let off = (y * cw + x) * 4 + 3;
                        rgba[off] = ((rgba[off] as f32) * f).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        EventEffect::ScrollUp {
            y1,
            y2,
            fadeaway_height,
            ..
        }
        | EventEffect::ScrollDown {
            y1,
            y2,
            fadeaway_height,
            ..
        } => {
            let top_y = y1.min(y2) * scales.scale_y;
            let bot_y = y1.max(y2) * scales.scale_y;
            let fh = fadeaway_height * scales.scale_y;
            for y in 0..ch {
                let sy = (cy + y as i32) as f32 + 0.5;
                let f = if sy < top_y || sy > bot_y {
                    0.0
                } else if fh > 0.5 {
                    let tf = ((sy - top_y) / fh).clamp(0.0, 1.0);
                    let bf = ((bot_y - sy) / fh).clamp(0.0, 1.0);
                    tf.min(bf)
                } else {
                    1.0
                };
                if f < 0.999 {
                    let row = y * cw * 4;
                    for x in 0..cw {
                        let off = row + x * 4 + 3;
                        rgba[off] = ((rgba[off] as f32) * f).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_clip_mask(
    rgba: &mut [u8],
    cx: i32,
    cy: i32,
    cw: usize,
    ch: usize,
    clip: &ClipSpec,
    scales: RenderScales,
    scratch: &mut Scratch,
) {
    match &clip.shape {
        ClipShape::Rect { x1, y1, x2, y2 } => {
            let rx1 = (x1.min(*x2) * scales.scale_x).round() as i32;
            let rx2 = (x1.max(*x2) * scales.scale_x).round() as i32;
            let ry1 = (y1.min(*y2) * scales.scale_y).round() as i32;
            let ry2 = (y1.max(*y2) * scales.scale_y).round() as i32;

            for y in 0..ch {
                let sy = cy + y as i32;
                let in_y = sy >= ry1 && sy < ry2;
                let row = y * cw * 4;
                for x in 0..cw {
                    let sx = cx + x as i32;
                    let inside = in_y && sx >= rx1 && sx < rx2;
                    let keep = if clip.inverse { !inside } else { inside };
                    if !keep {
                        rgba[row + x * 4 + 3] = 0;
                    }
                }
            }
        }
        ClipShape::Vector { scale, commands } => {
            let path = build_drawing_path(commands, *scale, scales.scale_x, scales.scale_y);
            if path.is_empty() {
                if !clip.inverse {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = 0;
                    }
                }
                return;
            }
            let clip_mask = rasterize_fill(&path, scratch);
            for y in 0..ch {
                let sy = cy + y as i32;
                let row = y * cw * 4;
                for x in 0..cw {
                    let sx = cx + x as i32;
                    let cov = if sx >= clip_mask.left
                        && sx < clip_mask.left + clip_mask.width as i32
                        && sy >= clip_mask.top
                        && sy < clip_mask.top + clip_mask.height as i32
                    {
                        let mx = (sx - clip_mask.left) as usize;
                        let my = (sy - clip_mask.top) as usize;
                        clip_mask.data[my * clip_mask.width + mx]
                    } else {
                        0
                    };
                    let factor = if clip.inverse { 255 - cov } else { cov };
                    let a_off = row + x * 4 + 3;
                    rgba[a_off] = ((rgba[a_off] as u32 * factor as u32 + 127) / 255) as u8;
                }
            }
        }
    }
}

fn build_fade_lut(fade_alpha: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate().skip(1) {
        *slot = ((i as f32) * fade_alpha).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

fn scale_region_alpha_and_trim(base: &EncodeRegion, fade_alpha: f32) -> Option<EncodeRegion> {
    if fade_alpha <= 0.001 {
        return None;
    }
    if fade_alpha >= 0.999 {
        return Some(base.clone());
    }
    let PixelBuffer::Rgba(src) = &base.pixels else {
        return None;
    };
    let lut = build_fade_lut(fade_alpha);
    let w = base.width as usize;
    let h = base.height as usize;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..h {
        let row = y * w * 4;
        for x in 0..w {
            let a = src[row + x * 4 + 3];
            if a != 0 && lut[a as usize] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return None;
    }
    let nw = max_x - min_x + 1;
    let nh = max_y - min_y + 1;
    let mut dst = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let src_row = ((min_y + y) * w + min_x) * 4;
        let dst_row = y * nw * 4;
        let d_slice = &mut dst[dst_row..dst_row + nw * 4];
        d_slice.copy_from_slice(&src[src_row..src_row + nw * 4]);
        for px in d_slice.chunks_exact_mut(4) {
            px[3] = lut[px[3] as usize];
        }
    }
    Some(EncodeRegion::from_rgba(
        base.x + min_x as u16,
        base.y + min_y as u16,
        nw as u16,
        nh as u16,
        dst,
    ))
}

fn eval_event_rect_clip_at(
    event: &TimedTextEvent,
    rel_ms: f32,
    dur_ms: f32,
    scales: RenderScales,
) -> Option<ClipSpec> {
    let mut effective_clip = event.clip.clone();
    for span in &event.spans {
        if let Some(rev) = span.reveal_offset_ms {
            if (rel_ms as u32) < rev {
                continue;
            }
        }
        for op in &span.overrides {
            if let OverrideOp::Clip(clip) = op {
                effective_clip = Some(clip.clone());
            }
        }
        for tr in &span.transforms {
            let t1 = tr.t1_ms.map(|v| v as f32).unwrap_or(0.0);
            let t2 = tr.t2_ms.map(|v| v as f32).unwrap_or(dur_ms);
            let k = if rel_ms <= t1 {
                0.0
            } else if rel_ms >= t2 || t2 <= t1 {
                1.0
            } else {
                let u = ((rel_ms - t1) / (t2 - t1)).clamp(0.0, 1.0);
                if tr.accel > 0.0 && (tr.accel - 1.0).abs() > 1e-6 {
                    u.powf(tr.accel)
                } else {
                    u
                }
            };
            if k <= 0.0 {
                continue;
            }
            for op in &tr.ops {
                if let OverrideOp::Clip(target_clip) = op {
                    if k >= 1.0 {
                        effective_clip = Some(target_clip.clone());
                    } else if let ClipSpec {
                        inverse: tgt_inv,
                        shape:
                            ClipShape::Rect {
                                x1: bx1,
                                y1: by1,
                                x2: bx2,
                                y2: by2,
                            },
                    } = target_clip
                    {
                        let start_rect = match effective_clip.as_ref() {
                            Some(ClipSpec {
                                inverse: cur_inv,
                                shape:
                                    ClipShape::Rect {
                                        x1: ax1,
                                        y1: ay1,
                                        x2: ax2,
                                        y2: ay2,
                                    },
                            }) if cur_inv == tgt_inv => Some((*ax1, *ay1, *ax2, *ay2)),
                            None => Some((0.0, 0.0, scales.play_res_x, scales.play_res_y)),
                            _ => None,
                        };
                        if let Some((ax1, ay1, ax2, ay2)) = start_rect {
                            effective_clip = Some(ClipSpec {
                                inverse: *tgt_inv,
                                shape: ClipShape::Rect {
                                    x1: lerp(ax1, *bx1, k),
                                    y1: lerp(ay1, *by1, k),
                                    x2: lerp(ax2, *bx2, k),
                                    y2: lerp(ay2, *by2, k),
                                },
                            });
                        } else if k >= 0.5 {
                            effective_clip = Some(target_clip.clone());
                        }
                    } else if k >= 0.5 {
                        effective_clip = Some(target_clip.clone());
                    }
                }
            }
        }
    }
    effective_clip
}

fn apply_rect_clip_and_fade_to_region(
    base: &EncodeRegion,
    clip: Option<&ClipSpec>,
    fade_alpha: f32,
    scales: RenderScales,
) -> Option<EncodeRegion> {
    if fade_alpha <= 0.001 {
        return None;
    }
    let Some(clip) = clip else {
        return scale_region_alpha_and_trim(base, fade_alpha);
    };
    let ClipShape::Rect { x1, y1, x2, y2 } = clip.shape else {
        return None;
    };
    let PixelBuffer::Rgba(src) = &base.pixels else {
        return None;
    };
    let bx = base.x as i32;
    let by = base.y as i32;
    let bw = base.width as usize;
    let bh = base.height as usize;

    let rx1 = (x1.min(x2) * scales.scale_x).round() as i32;
    let rx2 = (x1.max(x2) * scales.scale_x).round() as i32;
    let ry1 = (y1.min(y2) * scales.scale_y).round() as i32;
    let ry2 = (y1.max(y2) * scales.scale_y).round() as i32;

    let has_fade = fade_alpha < 0.999;
    let lut = if has_fade {
        build_fade_lut(fade_alpha)
    } else {
        [0u8; 256]
    };

    if !clip.inverse {
        let sx0 = bx.max(rx1);
        let sy0 = by.max(ry1);
        let sx1 = (bx + bw as i32).min(rx2);
        let sy1 = (by + bh as i32).min(ry2);
        if sx0 >= sx1 || sy0 >= sy1 {
            return None;
        }
        let lx0 = (sx0 - bx) as usize;
        let ly0 = (sy0 - by) as usize;
        let lx1 = (sx1 - bx) as usize;
        let ly1 = (sy1 - by) as usize;

        let mut min_x = lx1;
        let mut min_y = ly1;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut found = false;
        for y in ly0..ly1 {
            let row = y * bw * 4;
            for x in lx0..lx1 {
                let a = src[row + x * 4 + 3];
                let eff_a = if has_fade { lut[a as usize] } else { a };
                if eff_a != 0 {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if !found {
            return None;
        }
        let nw = max_x - min_x + 1;
        let nh = max_y - min_y + 1;
        let mut dst = vec![0u8; nw * nh * 4];
        for y in 0..nh {
            let src_row = ((min_y + y) * bw + min_x) * 4;
            let dst_row = y * nw * 4;
            let d_slice = &mut dst[dst_row..dst_row + nw * 4];
            d_slice.copy_from_slice(&src[src_row..src_row + nw * 4]);
            if has_fade {
                for px in d_slice.chunks_exact_mut(4) {
                    px[3] = lut[px[3] as usize];
                }
            }
        }
        Some(EncodeRegion::from_rgba(
            (bx + min_x as i32) as u16,
            (by + min_y as i32) as u16,
            nw as u16,
            nh as u16,
            dst,
        ))
    } else {
        // Inverse rectangular clip (`\iclip`)
        let mut min_x = bw;
        let mut min_y = bh;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut found = false;
        for y in 0..bh {
            let sy = by + y as i32;
            let in_y = sy >= ry1 && sy < ry2;
            let row = y * bw * 4;
            for x in 0..bw {
                let sx = bx + x as i32;
                if in_y && sx >= rx1 && sx < rx2 {
                    continue;
                }
                let a = src[row + x * 4 + 3];
                let eff_a = if has_fade { lut[a as usize] } else { a };
                if eff_a != 0 {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if !found {
            return None;
        }
        let nw = max_x - min_x + 1;
        let nh = max_y - min_y + 1;
        let mut dst = vec![0u8; nw * nh * 4];
        for y in 0..nh {
            let src_y = min_y + y;
            let sy = by + src_y as i32;
            let in_y = sy >= ry1 && sy < ry2;
            let src_row = (src_y * bw + min_x) * 4;
            let dst_row = y * nw * 4;
            let d_slice = &mut dst[dst_row..dst_row + nw * 4];
            d_slice.copy_from_slice(&src[src_row..src_row + nw * 4]);
            for (dx, px) in d_slice.chunks_exact_mut(4).enumerate() {
                let sx = bx + (min_x + dx) as i32;
                if in_y && sx >= rx1 && sx < rx2 {
                    px[3] = 0;
                } else if has_fade {
                    px[3] = lut[px[3] as usize];
                }
            }
        }
        Some(EncodeRegion::from_rgba(
            (bx + min_x as i32) as u16,
            (by + min_y as i32) as u16,
            nw as u16,
            nh as u16,
            dst,
        ))
    }
}

struct CachedRegionBase {
    discrete_phase: u64,
    cached_dy: f32,
    collision_box: Option<CollisionBox>,
    region: Option<EncodeRegion>,
}

struct CachedMoveBase {
    discrete_phase: u64,
    base_anchor_x: i32,
    base_anchor_y: i32,
    static_anchor_x: f32,
    static_anchor_y: f32,
    block_w: f32,
    block_h: f32,
    alignment: u8,
    effective_clip: Option<ClipSpec>,
    bitmap: Option<UnclampedBitmap>,
    too_large: bool,
}

struct CachedSegmentStatic {
    seg_id: usize,
    cached_dy: f32,
    collision_box: Option<CollisionBox>,
    region: Option<EncodeRegion>,
}

struct DocRenderCache {
    event_kinds: Vec<EventAnimKind>,
    region_bases: HashMap<usize, CachedRegionBase>,
    move_bases: HashMap<usize, CachedMoveBase>,
    segment_statics: HashMap<usize, CachedSegmentStatic>,
}

impl DocRenderCache {
    fn new(doc: &ParsedTextDocument) -> Self {
        let event_kinds = doc.events.iter().map(classify_event).collect();
        Self {
            event_kinds,
            region_bases: HashMap::new(),
            move_bases: HashMap::new(),
            segment_statics: HashMap::new(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_cached_move(
    entry: &CachedMoveBase,
    ev: &TimedTextEvent,
    rel_ms: f32,
    dur_ms: f32,
    fade_alpha: f32,
    scales: RenderScales,
    scratch: &mut Scratch,
) -> Option<EncodeRegion> {
    if fade_alpha <= 0.001 {
        return None;
    }
    let bmp = entry.bitmap.as_ref()?;
    let (cur_ax, cur_ay) = apply_motion_to_anchor(
        ev,
        rel_ms,
        dur_ms,
        entry.static_anchor_x,
        entry.static_anchor_y,
        entry.block_w,
        entry.block_h,
        entry.alignment,
        scales,
    );
    let dx = cur_ax as i32 - entry.base_anchor_x;
    let dy = cur_ay as i32 - entry.base_anchor_y;
    let dst_left = bmp.left + dx;
    let dst_top = bmp.top + dy;
    let sw = scales.screen_w as i32;
    let sh = scales.screen_h as i32;

    let x0 = dst_left.clamp(0, sw);
    let y0 = dst_top.clamp(0, sh);
    let x1 = (dst_left + bmp.width as i32).clamp(0, sw);
    let y1 = (dst_top + bmp.height as i32).clamp(0, sh);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    // Fast path: completely on-screen, opaque, no Banner/Scroll mask, no static clip.
    if x0 == dst_left
        && y0 == dst_top
        && x1 == dst_left + bmp.width as i32
        && y1 == dst_top + bmp.height as i32
        && fade_alpha >= 0.999
        && ev.effect == EventEffect::None
        && entry.effective_clip.is_none()
    {
        return Some(EncodeRegion::from_rgba(
            x0 as u16,
            y0 as u16,
            bmp.width as u16,
            bmp.height as u16,
            bmp.rgba.clone(),
        ));
    }

    let cw = (x1 - x0) as usize;
    let ch = (y1 - y0) as usize;
    let src_x0 = (x0 - dst_left) as usize;
    let src_y0 = (y0 - dst_top) as usize;
    let mut rgba = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src_off = ((src_y0 + y) * bmp.width + src_x0) * 4;
        let dst_off = y * cw * 4;
        rgba[dst_off..dst_off + cw * 4].copy_from_slice(&bmp.rgba[src_off..src_off + cw * 4]);
    }

    if fade_alpha < 0.999 {
        let lut = build_fade_lut(fade_alpha);
        for px in rgba.chunks_exact_mut(4) {
            px[3] = lut[px[3] as usize];
        }
    }

    apply_event_effect_mask(&mut rgba, x0, y0, cw, ch, ev.effect, scales);

    if let Some(clip) = &entry.effective_clip {
        apply_clip_mask(&mut rgba, x0, y0, cw, ch, clip, scales, scratch);
    }

    EncodeRegion::from_rgba(x0 as u16, y0 as u16, cw as u16, ch as u16, rgba).trim_transparent()
}

#[allow(clippy::too_many_arguments)]
fn render_frame_cached(
    doc: &ParsedTextDocument,
    active: &[(usize, &TimedTextEvent)],
    seg_id: usize,
    seg_start: u32,
    seg_end: u32,
    time_ms: u32,
    options: &TextRenderOptions,
    apply_simple_fade: bool,
    cache: &mut DocRenderCache,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> Result<Vec<EncodeRegion>, EncodeError> {
    let scales = RenderScales::from_doc(doc, options);
    let max_unclamped_pixels = (scales.screen_w as usize)
        .saturating_mul(scales.screen_h as usize)
        .saturating_mul(4)
        .max(4096 * 4096);

    // Filter to events visible at `time_ms` (fade_alpha > 0.001) and track effective caching kind.
    struct ActiveItem<'a> {
        idx: usize,
        ev: &'a TimedTextEvent,
        kind: EventAnimKind,
        use_seg_static: bool,
        phase: u64,
        rel_ms: f32,
        dur_ms: f32,
        fade_alpha: f32,
    }

    let mut visible: Vec<ActiveItem<'_>> = Vec::with_capacity(active.len());
    let mut auto_pos_count = 0usize;
    for &(idx, ev) in active {
        let rel_ms = time_ms.saturating_sub(ev.start_ms) as f32;
        let dur_ms = ev.end_ms.saturating_sub(ev.start_ms).max(1) as f32;
        let fade_alpha = compute_fade_alpha(ev.fade, rel_ms, dur_ms, apply_simple_fade);
        if fade_alpha <= 0.001 {
            continue;
        }
        let kind = cache.event_kinds[idx];
        let use_seg_static =
            kind == EventAnimKind::Dynamic && !event_is_varying_in_segment(ev, seg_start, seg_end);
        let phase = event_discrete_phase(ev, time_ms);
        if event_is_auto_positioned(ev) {
            auto_pos_count += 1;
        }
        visible.push(ActiveItem {
            idx,
            ev,
            kind,
            use_seg_static,
            phase,
            rel_ms,
            dur_ms,
            fade_alpha,
        });
    }

    if visible.is_empty() {
        return Ok(Vec::new());
    }

    // Step 1: If >= 2 auto-positioned events are simultaneously visible, resolve exact collision
    // vertical shifts `dy` using the same `compute_collision_dys` solver as `render_frame_internal`.
    let mut dynamic_layouts: Vec<Option<LaidOutEvent<'_>>> =
        (0..visible.len()).map(|_| None).collect();
    let mut resolved_dys: Vec<f32> = vec![0.0; visible.len()];

    if auto_pos_count >= 2 {
        let mut boxes: Vec<CollisionBox> = Vec::with_capacity(visible.len());
        let mut box_to_vis: Vec<usize> = Vec::with_capacity(visible.len());

        for (vi, item) in visible.iter().enumerate() {
            if !event_is_auto_positioned(item.ev) {
                continue;
            }
            match item.kind {
                EventAnimKind::Static | EventAnimKind::PureFade | EventAnimKind::PureRectClip => {
                    let needs_init = cache
                        .region_bases
                        .get(&item.idx)
                        .is_none_or(|b| b.discrete_phase != item.phase);
                    if needs_init {
                        let skip_clip = item.kind == EventAnimKind::PureRectClip;
                        if let Some(lo) = layout_event(
                            item.idx,
                            doc,
                            item.ev,
                            time_ms,
                            options,
                            scales,
                            false,
                            true,
                            resolver,
                        )? {
                            let cbox = lo.collision_box();
                            let region = rasterize_event_clamped(
                                &lo,
                                scales,
                                skip_clip,
                                resolver,
                                scale_ctx,
                                scratch,
                            )?;
                            cache.region_bases.insert(
                                item.idx,
                                CachedRegionBase {
                                    discrete_phase: item.phase,
                                    cached_dy: 0.0,
                                    collision_box: Some(cbox),
                                    region,
                                },
                            );
                        } else {
                            cache.region_bases.insert(
                                item.idx,
                                CachedRegionBase {
                                    discrete_phase: item.phase,
                                    cached_dy: 0.0,
                                    collision_box: None,
                                    region: None,
                                },
                            );
                        }
                    }
                    if let Some(cbox) = cache
                        .region_bases
                        .get(&item.idx)
                        .and_then(|b| b.collision_box)
                    {
                        boxes.push(cbox);
                        box_to_vis.push(vi);
                    }
                }
                EventAnimKind::Dynamic if item.use_seg_static => {
                    let needs_init = cache
                        .segment_statics
                        .get(&item.idx)
                        .is_none_or(|b| b.seg_id != seg_id);
                    if needs_init {
                        if let Some(lo) = layout_event(
                            item.idx,
                            doc,
                            item.ev,
                            time_ms,
                            options,
                            scales,
                            apply_simple_fade,
                            false,
                            resolver,
                        )? {
                            let cbox = lo.collision_box();
                            let region =
                                rasterize_event(&lo, scales, resolver, scale_ctx, scratch)?;
                            cache.segment_statics.insert(
                                item.idx,
                                CachedSegmentStatic {
                                    seg_id,
                                    cached_dy: 0.0,
                                    collision_box: Some(cbox),
                                    region,
                                },
                            );
                        } else {
                            cache.segment_statics.insert(
                                item.idx,
                                CachedSegmentStatic {
                                    seg_id,
                                    cached_dy: 0.0,
                                    collision_box: None,
                                    region: None,
                                },
                            );
                        }
                    }
                    if let Some(cbox) = cache
                        .segment_statics
                        .get(&item.idx)
                        .and_then(|b| b.collision_box)
                    {
                        boxes.push(cbox);
                        box_to_vis.push(vi);
                    }
                }
                EventAnimKind::Dynamic | EventAnimKind::PureMove => {
                    if let Some(lo) = layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        apply_simple_fade,
                        false,
                        resolver,
                    )? {
                        boxes.push(lo.collision_box());
                        box_to_vis.push(vi);
                        dynamic_layouts[vi] = Some(lo);
                    }
                }
            }
        }

        if boxes.len() >= 2 {
            let dys =
                compute_collision_dys(&boxes, doc.script_info.collisions_reverse, scales.screen_h);
            for (bi, dy) in dys.into_iter().enumerate() {
                resolved_dys[box_to_vis[bi]] = dy;
            }
        }
    }

    // Step 2: Emit each visible event's region in exact layer/document order using its cache tier.
    let mut regions: Vec<EncodeRegion> = Vec::with_capacity(visible.len());
    for (vi, item) in visible.iter().enumerate() {
        let dy = resolved_dys[vi];
        match item.kind {
            EventAnimKind::Static | EventAnimKind::PureFade | EventAnimKind::PureRectClip => {
                let skip_clip = item.kind == EventAnimKind::PureRectClip;
                let needs_render = cache.region_bases.get(&item.idx).is_none_or(|b| {
                    b.discrete_phase != item.phase || (b.cached_dy - dy).abs() > 1e-3
                });
                if needs_render {
                    if let Some(mut lo) = layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        false,
                        true,
                        resolver,
                    )? {
                        let cbox = lo.collision_box();
                        if dy.abs() > 1e-3 {
                            lo.block_y += dy;
                            lo.anchor_y += dy;
                        }
                        let region = rasterize_event_clamped(
                            &lo,
                            scales,
                            skip_clip,
                            resolver,
                            scale_ctx,
                            scratch,
                        )?;
                        cache.region_bases.insert(
                            item.idx,
                            CachedRegionBase {
                                discrete_phase: item.phase,
                                cached_dy: dy,
                                collision_box: Some(cbox),
                                region,
                            },
                        );
                    } else {
                        cache.region_bases.insert(
                            item.idx,
                            CachedRegionBase {
                                discrete_phase: item.phase,
                                cached_dy: dy,
                                collision_box: None,
                                region: None,
                            },
                        );
                    }
                }
                let base_opt = cache
                    .region_bases
                    .get(&item.idx)
                    .and_then(|b| b.region.as_ref());
                let reg_opt = match (item.kind, base_opt) {
                    (_, None) => None,
                    (EventAnimKind::Static, Some(base)) => Some(base.clone()),
                    (EventAnimKind::PureFade, Some(base)) => {
                        scale_region_alpha_and_trim(base, item.fade_alpha)
                    }
                    (EventAnimKind::PureRectClip, Some(base)) => {
                        let eff_clip =
                            eval_event_rect_clip_at(item.ev, item.rel_ms, item.dur_ms, scales);
                        apply_rect_clip_and_fade_to_region(
                            base,
                            eff_clip.as_ref(),
                            item.fade_alpha,
                            scales,
                        )
                    }
                    _ => None,
                };
                if let Some(reg) = reg_opt {
                    regions.push(reg);
                }
            }
            EventAnimKind::PureMove => {
                let needs_render = cache
                    .move_bases
                    .get(&item.idx)
                    .is_none_or(|b| b.discrete_phase != item.phase);
                if needs_render {
                    if let Some(lo) = layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        false,
                        true,
                        resolver,
                    )? {
                        match rasterize_event_unclamped(
                            &lo,
                            scales,
                            max_unclamped_pixels,
                            resolver,
                            scale_ctx,
                            scratch,
                        ) {
                            UnclampedRasterResult::Bitmap(bmp) => {
                                cache.move_bases.insert(
                                    item.idx,
                                    CachedMoveBase {
                                        discrete_phase: item.phase,
                                        base_anchor_x: lo.anchor_x as i32,
                                        base_anchor_y: lo.anchor_y as i32,
                                        static_anchor_x: lo.static_anchor_x,
                                        static_anchor_y: lo.static_anchor_y,
                                        block_w: lo.block_w,
                                        block_h: lo.block_h,
                                        alignment: lo.alignment,
                                        effective_clip: lo.effective_clip,
                                        bitmap: Some(bmp),
                                        too_large: false,
                                    },
                                );
                            }
                            UnclampedRasterResult::Empty => {
                                cache.move_bases.insert(
                                    item.idx,
                                    CachedMoveBase {
                                        discrete_phase: item.phase,
                                        base_anchor_x: lo.anchor_x as i32,
                                        base_anchor_y: lo.anchor_y as i32,
                                        static_anchor_x: lo.static_anchor_x,
                                        static_anchor_y: lo.static_anchor_y,
                                        block_w: lo.block_w,
                                        block_h: lo.block_h,
                                        alignment: lo.alignment,
                                        effective_clip: lo.effective_clip,
                                        bitmap: None,
                                        too_large: false,
                                    },
                                );
                            }
                            UnclampedRasterResult::TooLarge => {
                                cache.move_bases.insert(
                                    item.idx,
                                    CachedMoveBase {
                                        discrete_phase: item.phase,
                                        base_anchor_x: 0,
                                        base_anchor_y: 0,
                                        static_anchor_x: 0.0,
                                        static_anchor_y: 0.0,
                                        block_w: 0.0,
                                        block_h: 0.0,
                                        alignment: lo.alignment,
                                        effective_clip: None,
                                        bitmap: None,
                                        too_large: true,
                                    },
                                );
                            }
                        }
                    } else {
                        cache.move_bases.insert(
                            item.idx,
                            CachedMoveBase {
                                discrete_phase: item.phase,
                                base_anchor_x: 0,
                                base_anchor_y: 0,
                                static_anchor_x: 0.0,
                                static_anchor_y: 0.0,
                                block_w: 0.0,
                                block_h: 0.0,
                                alignment: 2,
                                effective_clip: None,
                                bitmap: None,
                                too_large: false,
                            },
                        );
                    }
                }
                let entry = cache.move_bases.get(&item.idx).unwrap();
                if entry.too_large {
                    if let Some(lo) = layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        apply_simple_fade,
                        false,
                        resolver,
                    )? {
                        if let Some(reg) =
                            rasterize_event(&lo, scales, resolver, scale_ctx, scratch)?
                        {
                            regions.push(reg);
                        }
                    }
                } else if let Some(reg) = eval_cached_move(
                    entry,
                    item.ev,
                    item.rel_ms,
                    item.dur_ms,
                    item.fade_alpha,
                    scales,
                    scratch,
                ) {
                    regions.push(reg);
                }
            }
            EventAnimKind::Dynamic if item.use_seg_static => {
                let needs_render = cache.segment_statics.get(&item.idx).is_none_or(|b| {
                    b.seg_id != seg_id || (b.cached_dy - dy).abs() > 1e-3
                });
                if needs_render {
                    if let Some(mut lo) = layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        apply_simple_fade,
                        false,
                        resolver,
                    )? {
                        let cbox = lo.collision_box();
                        if dy.abs() > 1e-3 {
                            lo.block_y += dy;
                            lo.anchor_y += dy;
                        }
                        let region = rasterize_event(&lo, scales, resolver, scale_ctx, scratch)?;
                        cache.segment_statics.insert(
                            item.idx,
                            CachedSegmentStatic {
                                seg_id,
                                cached_dy: dy,
                                collision_box: Some(cbox),
                                region,
                            },
                        );
                    } else {
                        cache.segment_statics.insert(
                            item.idx,
                            CachedSegmentStatic {
                                seg_id,
                                cached_dy: dy,
                                collision_box: None,
                                region: None,
                            },
                        );
                    }
                }
                if let Some(reg) = cache
                    .segment_statics
                    .get(&item.idx)
                    .and_then(|b| b.region.as_ref())
                {
                    regions.push(reg.clone());
                }
            }
            EventAnimKind::Dynamic => {
                let lo_opt = if let Some(existing) = dynamic_layouts[vi].take() {
                    Some(existing)
                } else {
                    layout_event(
                        item.idx,
                        doc,
                        item.ev,
                        time_ms,
                        options,
                        scales,
                        apply_simple_fade,
                        false,
                        resolver,
                    )?
                };
                if let Some(mut lo) = lo_opt {
                    if dy.abs() > 1e-3 {
                        lo.block_y += dy;
                        lo.anchor_y += dy;
                    }
                    if let Some(reg) = rasterize_event(&lo, scales, resolver, scale_ctx, scratch)? {
                        regions.push(reg);
                    }
                }
            }
        }
    }

    Ok(regions)
}

fn render_frame_internal(
    doc: &ParsedTextDocument,
    time_ms: u32,
    options: &TextRenderOptions,
    apply_simple_fade: bool,
    resolver: &mut FontResolver<'_>,
    scale_ctx: &mut ScaleContext,
    scratch: &mut Scratch,
) -> Result<Vec<EncodeRegion>, EncodeError> {
    let scales = RenderScales::from_doc(doc, options);

    // Collect active events at `time_ms`, sorted by ASS `layer` ascending (then doc order).
    let mut active: Vec<(usize, &TimedTextEvent)> = doc
        .events
        .iter()
        .enumerate()
        .filter(|(_, ev)| ev.start_ms <= time_ms && time_ms < ev.end_ms)
        .collect();

    if active.is_empty() {
        return Ok(Vec::new());
    }

    active.sort_by_key(|&(idx, ev)| (ev.layer, idx));

    let mut laid_out: Vec<LaidOutEvent<'_>> = Vec::with_capacity(active.len());
    for (idx, ev) in active {
        if let Some(lo) = layout_event(
            idx,
            doc,
            ev,
            time_ms,
            options,
            scales,
            apply_simple_fade,
            false,
            resolver,
        )? {
            laid_out.push(lo);
        }
    }

    if laid_out.is_empty() {
        return Ok(Vec::new());
    }

    resolve_collisions(
        &mut laid_out,
        doc.script_info.collisions_reverse,
        scales.screen_h,
    );

    let mut regions = Vec::with_capacity(laid_out.len());
    for lo in &laid_out {
        if let Some(region) = rasterize_event(lo, scales, resolver, scale_ctx, scratch)? {
            regions.push(region);
        }
    }

    Ok(regions)
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    /// Discover a native Linux TTF font for text tests, if available.
    fn find_system_ttf() -> Option<Vec<u8>> {
        let candidates = [
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
        ];
        for path in candidates {
            if let Ok(bytes) = std::fs::read(path) {
                return Some(bytes);
            }
        }
        None
    }

    fn find_arabic_or_hebrew_ttf() -> Option<Vec<u8>> {
        let candidates = [
            "/usr/share/fonts/noto/NotoSansHebrew-Regular.ttf",
            "/usr/share/fonts/noto/NotoNaskhArabic-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ];
        for path in candidates {
            if let Ok(bytes) = std::fs::read(path) {
                return Some(bytes);
            }
        }
        None
    }

    fn count_opaque_pixels(region: &EncodeRegion) -> usize {
        match &region.pixels {
            PixelBuffer::Rgba(buf) => buf.chunks_exact(4).filter(|p| p[3] > 0).count(),
            PixelBuffer::Indexed { indices, palette } => indices
                .iter()
                .filter(|&&i| palette.get(i as usize).is_some_and(|c| c[3] > 0))
                .count(),
        }
    }

    fn mean_alpha(region: &EncodeRegion) -> f32 {
        match &region.pixels {
            PixelBuffer::Rgba(buf) => {
                let mut sum = 0u64;
                let mut cnt = 0u64;
                for p in buf.chunks_exact(4) {
                    if p[3] > 0 {
                        sum += p[3] as u64;
                        cnt += 1;
                    }
                }
                if cnt == 0 {
                    0.0
                } else {
                    sum as f32 / cnt as f32
                }
            }
            _ => 0.0,
        }
    }

    fn count_color_pixels(
        region: &EncodeRegion,
        pred: impl Fn([u8; 4]) -> bool,
    ) -> usize {
        match &region.pixels {
            PixelBuffer::Rgba(buf) => buf
                .chunks_exact(4)
                .filter(|p| pred([p[0], p[1], p[2], p[3]]))
                .count(),
            _ => 0,
        }
    }

    fn make_drawing_event(
        start_ms: u32,
        end_ms: u32,
        commands: Vec<DrawingCommand>,
    ) -> TimedTextEvent {
        TimedTextEvent {
            layer: 0,
            start_ms,
            end_ms,
            style_name: "Default".to_string(),
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
            effect: EventEffect::None,
            alignment_override: Some(7), // top-left
            pos: Some((100.0, 100.0)),
            move_effect: None,
            origin: None,
            fade: None,
            clip: None,
            wrap_style_override: None,
            spans: vec![StyledSpan {
                content: SpanContent::Drawing { scale: 1, commands },
                overrides: Vec::new(),
                transforms: Vec::new(),
                karaoke: None,
                reveal_offset_ms: None,
            }],
            forced: false,
            vtt_box: None,
        }
    }

    fn square_commands(size: f32) -> Vec<DrawingCommand> {
        vec![
            DrawingCommand::MoveTo(0.0, 0.0),
            DrawingCommand::LineTo(size, 0.0),
            DrawingCommand::LineTo(size, size),
            DrawingCommand::LineTo(0.0, size),
        ]
    }

    #[test]
    fn error_when_zero_fonts_for_text_but_drawings_succeed() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        // Text without fonts returns TextError.
        let text_cues = vec![PlainTextCue {
            start_ms: 0,
            end_ms: 1000,
            text: "Hello".to_string(),
            style: None,
            forced: false,
        }];
        let err = engine.render_plain_cues(&text_cues, &opts).unwrap_err();
        assert!(matches!(err, EncodeError::TextError(_)));

        // Vector `\p1` drawing renders cleanly with zero fonts!
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;
        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![make_drawing_event(0, 1000, square_commands(80.0))],
            embedded_fonts: Vec::new(),
        };

        let cues = engine.render_document(&doc, &opts).unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].regions.len(), 1);
        let r = &cues[0].regions[0];
        assert!((r.width as i32 - 80).abs() <= 2, "got width {}", r.width);
        assert!((r.height as i32 - 80).abs() <= 2, "got height {}", r.height);
        assert!(count_opaque_pixels(r) >= 6000);
    }

    #[test]
    fn drawing_bspline_blur_and_3d_rotation() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let mut style = TextStyle::default();
        style.outline_x = 4.0;
        style.outline_y = 2.0; // anisotropic border!
        style.shadow_x = 5.0;
        style.shadow_y = 5.0;
        style.primary_color = AssColor::rgba(255, 0, 0, 255);
        style.outline_color = AssColor::rgba(0, 255, 0, 255);
        style.back_color = AssColor::rgba(0, 0, 255, 200);

        // Closed B-spline diamond + blur + 2D/3D rotations (\frz, \frx).
        let spline_cmds = vec![
            DrawingCommand::MoveTo(50.0, 0.0),
            DrawingCommand::SplineStart(100.0, 50.0),
            DrawingCommand::SplinePoint(50.0, 100.0),
            DrawingCommand::SplinePoint(0.0, 50.0),
            DrawingCommand::SplineClose,
        ];
        let mut ev = make_drawing_event(0, 1000, spline_cmds);
        ev.pos = Some((200.0, 120.0));
        ev.spans[0].overrides = vec![
            OverrideOp::Blur(3.0),
            OverrideOp::BlurEdges(2),
            OverrideOp::RotateZ(30.0),
            OverrideOp::RotateX(35.0),
        ];

        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev],
            embedded_fonts: Vec::new(),
        };

        let regions = engine.render_event_at_time(&doc, 500, &opts).unwrap();
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        assert!(r.width > 40 && r.height > 40);
        // Verify red fill, green outline, and blue shadow all rendered.
        assert!(count_color_pixels(r, |p| p[3] > 50 && p[0] > 180 && p[1] < 80) > 100);
        assert!(count_color_pixels(r, |p| p[3] > 30 && p[1] > 100 && p[0] < 100) > 20);
        assert!(count_color_pixels(r, |p| p[3] > 20 && p[2] > 100 && p[0] < 80) > 20);
    }

    #[test]
    fn rect_and_vector_clip_and_iclip() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;

        // 100x100 square at (100, 100) -> occupies x=[100..200], y=[100..200].
        let mut ev_rect_clip = make_drawing_event(0, 1000, square_commands(100.0));
        ev_rect_clip.clip = Some(ClipSpec {
            inverse: false,
            shape: ClipShape::Rect {
                x1: 100.0,
                y1: 100.0,
                x2: 140.0,
                y2: 200.0,
            },
        });

        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_rect_clip],
            embedded_fonts: Vec::new(),
        };
        let regs = engine.render_event_at_time(&doc, 100, &opts).unwrap();
        assert_eq!(regs.len(), 1);
        assert!((regs[0].width as i32 - 40).abs() <= 1, "clipped width {}", regs[0].width);
        assert!((regs[0].height as i32 - 100).abs() <= 1);

        // Vector \iclip punching a 40x40 hole out of the center of the 100x100 square.
        let mut ev_vec_iclip = make_drawing_event(0, 1000, square_commands(100.0));
        ev_vec_iclip.clip = Some(ClipSpec {
            inverse: true,
            shape: ClipShape::Vector {
                scale: 1,
                commands: vec![
                    DrawingCommand::MoveTo(130.0, 130.0),
                    DrawingCommand::LineTo(170.0, 130.0),
                    DrawingCommand::LineTo(170.0, 170.0),
                    DrawingCommand::LineTo(130.0, 170.0),
                ],
            },
        });
        let doc2 = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev_vec_iclip],
            embedded_fonts: Vec::new(),
        };
        let regs2 = engine.render_event_at_time(&doc2, 100, &opts).unwrap();
        assert_eq!(regs2.len(), 1);
        let filled = count_opaque_pixels(&regs2[0]);
        // 100*100 - 40*40 = 8400
        assert!(
            (filled as i32 - 8400).abs() < 300,
            "expected ~8400 pixels after iclip hole, got {filled}"
        );
    }

    #[test]
    fn fad_hint_optimization_vs_sampled_frames() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;

        let mut ev = make_drawing_event(0, 1000, square_commands(60.0));
        ev.fade = Some(FadeEffect::Simple {
            fade_in_ms: 300,
            fade_out_ms: 300,
        });
        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev],
            embedded_fonts: Vec::new(),
        };

        // optimize_simple_fade = true -> single full-opacity cue with FadeSpec hint.
        let opts_opt = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            optimize_simple_fade: true,
            ..Default::default()
        };
        let cues_opt = engine.render_document(&doc, &opts_opt).unwrap();
        assert_eq!(cues_opt.len(), 1);
        assert_eq!(
            cues_opt[0].fade,
            Some(FadeSpec {
                fade_in_ms: 300,
                fade_out_ms: 300
            })
        );
        assert!(mean_alpha(&cues_opt[0].regions[0]) > 250.0);

        // optimize_simple_fade = false -> sampled frames with varying alpha.
        let opts_sample = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            optimize_simple_fade: false,
            animation_fps: Some(10.0),
            ..Default::default()
        };
        let cues_sampled = engine.render_document(&doc, &opts_sample).unwrap();
        assert!(cues_sampled.len() >= 5, "expected sampled cues, got {}", cues_sampled.len());
        assert!(cues_sampled.iter().all(|c| c.fade.is_none()));
        let first_a = mean_alpha(&cues_sampled[0].regions[0]);
        let mid_a = mean_alpha(&cues_sampled[cues_sampled.len() / 2].regions[0]);
        assert!(first_a < mid_a - 50.0, "expected fade-in ramp: {first_a} vs {mid_a}");
    }

    #[test]
    fn move_and_animated_t_transform() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;
        style.primary_color = AssColor::rgba(255, 0, 0, 255);

        let mut ev = make_drawing_event(0, 1000, square_commands(40.0));
        ev.pos = None;
        ev.move_effect = Some(MoveEffect {
            x1: 50.0,
            y1: 50.0,
            x2: 250.0,
            y2: 150.0,
            t1: Some(0),
            t2: Some(1000),
        });
        ev.spans[0].transforms.push(AnimatedTransform {
            t1_ms: Some(0),
            t2_ms: Some(1000),
            accel: 1.0,
            ops: vec![OverrideOp::PrimaryColor([0, 0, 255])],
        });

        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev],
            embedded_fonts: Vec::new(),
        };
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            animation_fps: Some(10.0),
            ..Default::default()
        };

        let r0 = &engine.render_event_at_time(&doc, 0, &opts).unwrap()[0];
        let r500 = &engine.render_event_at_time(&doc, 500, &opts).unwrap()[0];
        let r990 = &engine.render_event_at_time(&doc, 990, &opts).unwrap()[0];
        assert!(r0.x < r500.x && r500.x < r990.x, "x progression: {}, {}, {}", r0.x, r500.x, r990.x);
        assert!(r0.y < r500.y && r500.y < r990.y, "y progression: {}, {}, {}", r0.y, r500.y, r990.y);

        // Color transitions from red -> purple -> blue
        let blue_at_0 = count_color_pixels(r0, |p| p[3] > 200 && p[2] > 180);
        let blue_at_end = count_color_pixels(r990, |p| p[3] > 200 && p[2] > 180);
        assert_eq!(blue_at_0, 0);
        assert!(blue_at_end > 1000);

        // Static midpoint snapshot mode (`animation_fps = Some(0.0)`) emits 1 cue.
        let opts_static = TextRenderOptions {
            animation_fps: Some(0.0),
            ..opts
        };
        let static_cues = engine.render_document(&doc, &opts_static).unwrap();
        assert_eq!(static_cues.len(), 1);
    }

    #[test]
    fn karaoke_instant_and_kf_wipe() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;
        style.primary_color = AssColor::rgba(255, 255, 0, 255); // yellow active
        style.secondary_color = AssColor::rgba(0, 0, 255, 255); // blue inactive

        // Test \k exact discrete step boundary.
        let mut ev_k = make_drawing_event(0, 1000, square_commands(40.0));
        ev_k.spans[0].karaoke = Some(KaraokeTiming {
            kind: KaraokeKind::Instant,
            start_offset_ms: 500,
            duration_ms: 500,
        });
        let doc_k = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_k],
            embedded_fonts: Vec::new(),
        };
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let cues_k = engine.render_document(&doc_k, &opts).unwrap();
        assert_eq!(cues_k.len(), 2, "\\k should produce exact 2 discrete cues");
        assert_eq!((cues_k[0].start_ms, cues_k[0].end_ms), (0, 500));
        assert_eq!((cues_k[1].start_ms, cues_k[1].end_ms), (500, 1000));
        assert!(count_color_pixels(&cues_k[0].regions[0], |p| p[3] > 200 && p[2] > 200) > 1000);
        assert!(count_color_pixels(&cues_k[1].regions[0], |p| p[3] > 200 && p[0] > 200 && p[1] > 200) > 1000);

        // Test \kf horizontal wipe at midpoint -> roughly half yellow, half blue!
        let mut ev_kf = make_drawing_event(0, 1000, square_commands(100.0));
        ev_kf.spans[0].karaoke = Some(KaraokeTiming {
            kind: KaraokeKind::Fill,
            start_offset_ms: 0,
            duration_ms: 1000,
        });
        let doc_kf = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev_kf],
            embedded_fonts: Vec::new(),
        };
        let r_mid = &engine.render_event_at_time(&doc_kf, 500, &opts).unwrap()[0];
        let yellow_px = count_color_pixels(r_mid, |p| p[3] > 200 && p[0] > 200 && p[1] > 200 && p[2] < 50);
        let blue_px = count_color_pixels(r_mid, |p| p[3] > 200 && p[2] > 200 && p[0] < 50);
        assert!(yellow_px > 4000 && blue_px > 4000, "kf midpoint yellow={yellow_px}, blue={blue_px}");
    }

    #[test]
    fn collision_avoidance_stacking_normal_and_reverse() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 0.0;
        style.outline_y = 0.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;
        style.alignment = 2; // bottom-center

        let mut ev1 = make_drawing_event(0, 2000, square_commands(50.0));
        ev1.pos = None;
        ev1.alignment_override = Some(2);
        ev1.spans[0].overrides = vec![OverrideOp::PrimaryColor([255, 0, 0])]; // red = event 1

        let mut ev2 = make_drawing_event(500, 2000, square_commands(50.0));
        ev2.pos = None;
        ev2.alignment_override = Some(2);
        ev2.spans[0].overrides = vec![OverrideOp::PrimaryColor([0, 255, 0])]; // green = event 2

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        // Normal: ev1 stays at bottom, ev2 stacks ABOVE ev1 (`ev2.y < ev1.y`), no overlap.
        let doc_normal = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                collisions_reverse: false,
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev1.clone(), ev2.clone()],
            embedded_fonts: Vec::new(),
        };
        let regs_norm = engine.render_event_at_time(&doc_normal, 1000, &opts).unwrap();
        assert_eq!(regs_norm.len(), 2);
        assert!(!regs_norm[0].overlaps(&regs_norm[1]));
        assert!(regs_norm[1].y < regs_norm[0].y, "normal: ev2 above ev1 ({} vs {})", regs_norm[1].y, regs_norm[0].y);

        // Reverse: ev2 takes bottom, ev1 stacks ABOVE ev2 (`ev1.y < ev2.y`).
        let doc_rev = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                collisions_reverse: true,
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev1, ev2],
            embedded_fonts: Vec::new(),
        };
        let regs_rev = engine.render_event_at_time(&doc_rev, 1000, &opts).unwrap();
        assert_eq!(regs_rev.len(), 2);
        assert!(!regs_rev[0].overlaps(&regs_rev[1]));
        assert!(regs_rev[0].y < regs_rev[1].y, "reverse: ev1 above ev2 ({} vs {})", regs_rev[0].y, regs_rev[1].y);
    }

    #[test]
    fn text_rasterization_bold_italic_outline_shadow_and_wrap_styles() {
        let Some(ttf) = find_system_ttf() else {
            return; // skip if running in minimal container without system fonts
        };
        let mut engine = TextSubtitleEngine::new();
        let loaded = engine.add_font_data(ttf);
        assert!(loaded >= 1);
        assert_eq!(engine.font_count(), loaded);

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        // 1. Plain text rasterization
        let cues = engine
            .render_plain_cues(
                &[PlainTextCue {
                    start_ms: 100,
                    end_ms: 1500,
                    text: "Hello World!\nSecond Line".to_string(),
                    style: None,
                    forced: true,
                }],
                &opts,
            )
            .unwrap();
        assert_eq!(cues.len(), 1);
        assert!(cues[0].forced);
        assert_eq!(cues[0].regions.len(), 1);
        let r = &cues[0].regions[0];
        assert!(r.width > 50 && r.height > 40);
        assert!(count_opaque_pixels(r) > 500);

        // 2. Bold + italic + outline + shadow + blur + underline
        let mut styled_ev = TimedTextEvent {
            layer: 0,
            start_ms: 0,
            end_ms: 1000,
            style_name: "Default".to_string(),
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
            effect: EventEffect::None,
            alignment_override: Some(5),
            pos: None,
            move_effect: None,
            origin: None,
            fade: None,
            clip: None,
            wrap_style_override: None,
            spans: vec![StyledSpan {
                content: SpanContent::Text("Styled!".to_string()),
                overrides: vec![
                    OverrideOp::Bold(700),
                    OverrideOp::Italic(true),
                    OverrideOp::Underline(true),
                    OverrideOp::PrimaryColor([255, 255, 0]),
                    OverrideOp::OutlineColor([255, 0, 0]),
                    OverrideOp::Border(3.0),
                    OverrideOp::Shadow(4.0),
                    OverrideOp::Blur(1.5),
                ],
                transforms: Vec::new(),
                karaoke: None,
                reveal_offset_ms: None,
            }],
            forced: false,
            vtt_box: None,
        };
        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![TextStyle::default()],
            events: vec![styled_ev.clone()],
            embedded_fonts: Vec::new(),
        };
        let sr = &engine.render_event_at_time(&doc, 200, &opts).unwrap()[0];
        assert!(count_color_pixels(sr, |p| p[3] > 100 && p[0] > 180 && p[1] > 180) > 100);
        assert!(count_color_pixels(sr, |p| p[3] > 80 && p[0] > 150 && p[1] < 80) > 50);

        // 3. WrapStyle 0, 1, 2, 3 comparison on a narrow canvas
        let long_text = "Alpha Beta Gamma Delta Epsilon Zeta";
        let mut widths_and_heights = Vec::new();
        for ws in 0u8..=3u8 {
            styled_ev.spans = vec![StyledSpan::text(long_text)];
            styled_ev.wrap_style_override = Some(ws);
            let mut st = TextStyle::default();
            st.font_size = 36.0;
            st.margin_l = 120.0;
            st.margin_r = 120.0;
            let ws_doc = ParsedTextDocument {
                format: TextFormat::Ass,
                script_info: ScriptInfo {
                    play_res_x: Some(640.0),
                    play_res_y: Some(360.0),
                    wrap_style: ws,
                    ..Default::default()
                },
                styles: vec![st],
                events: vec![styled_ev.clone()],
                embedded_fonts: Vec::new(),
            };
            let reg = &engine.render_event_at_time(&ws_doc, 200, &opts).unwrap()[0];
            widths_and_heights.push((ws, reg.width, reg.height));
        }
        // WrapStyle 2 (no auto-wrap) must be significantly shorter in height and wider than WrapStyle 0/1/3!
        let (_, w0, h0) = widths_and_heights[0];
        let (_, w1, h1) = widths_and_heights[1];
        let (_, w2, h2) = widths_and_heights[2];
        let (_, w3, h3) = widths_and_heights[3];
        assert!(h0 > h2 + 15 && h1 > h2 + 15 && h3 > h2 + 15, "wrap heights: {widths_and_heights:?}");
        assert!(w2 > w0 && w2 > w1 && w2 > w3, "wrap widths: {widths_and_heights:?}");
    }

    #[test]
    fn bidi_rtl_shaping_and_reordering() {
        let Some(ttf) = find_arabic_or_hebrew_ttf() else {
            return;
        };
        let mut engine = TextSubtitleEngine::new();
        engine.add_font_data(ttf);
        if let Some(latin) = find_system_ttf() {
            engine.add_font_data(latin);
        }

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        // Mixed BiDi: Latin + Hebrew / Arabic
        let cues = engine
            .render_plain_cues(
                &[PlainTextCue {
                    start_ms: 0,
                    end_ms: 1000,
                    text: "Hello שלום مرحبا 123".to_string(),
                    style: None,
                    forced: false,
                }],
                &opts,
            )
            .unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].regions.len(), 1);
        assert!(count_opaque_pixels(&cues[0].regions[0]) > 200);
    }

    #[test]
    fn semi_transparent_fill_prevents_outline_bleed_through() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        // Semi-transparent red primary fill (alpha=128) + bright opaque green outline.
        style.primary_color = AssColor::rgba(255, 0, 0, 128);
        style.outline_color = AssColor::rgba(0, 255, 0, 255);
        style.outline_x = 6.0;
        style.outline_y = 6.0;
        style.shadow_x = 0.0;
        style.shadow_y = 0.0;

        let ev = make_drawing_event(0, 1000, square_commands(60.0));
        let doc = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev],
            embedded_fonts: Vec::new(),
        };
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        let r = &engine.render_event_at_time(&doc, 100, &opts).unwrap()[0];
        let PixelBuffer::Rgba(buf) = &r.pixels else {
            panic!("expected RGBA");
        };
        // Center pixel of the square should be pure semi-transparent red (NO green bleed!).
        let cx = r.width as usize / 2;
        let cy = r.height as usize / 2;
        let off = (cy * r.width as usize + cx) * 4;
        let center = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
        assert_eq!(center[0], 255, "center should be red: {center:?}");
        assert_eq!(center[1], 0, "outline green must not bleed under semi-transparent fill: {center:?}");
        assert!((center[3] as i32 - 128).abs() <= 2, "center alpha should stay ~128: {center:?}");
        // Border pixels should still be bright green!
        assert!(count_color_pixels(r, |p| p[3] > 200 && p[1] > 200 && p[0] < 30) > 400);
    }

    #[test]
    fn opaque_box_and_karaoke_ko_and_complex_fade() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };

        // 1. BorderStyle::OpaqueBox + OpaqueBoxNoShadow
        for bstyle in [BorderStyle::OpaqueBox, BorderStyle::OpaqueBoxNoShadow] {
            let mut st = TextStyle::default();
            st.border_style = bstyle;
            st.outline_x = 10.0;
            st.outline_y = 10.0;
            st.outline_color = AssColor::rgba(0, 0, 200, 255);
            st.back_color = AssColor::rgba(0, 120, 200, 200);
            st.primary_color = AssColor::WHITE;
            let doc = ParsedTextDocument {
                format: TextFormat::Ass,
                script_info: ScriptInfo {
                    play_res_x: Some(640.0),
                    play_res_y: Some(360.0),
                    ..Default::default()
                },
                styles: vec![st],
                events: vec![make_drawing_event(0, 1000, square_commands(40.0))],
                embedded_fonts: Vec::new(),
            };
            let r = &engine.render_event_at_time(&doc, 100, &opts).unwrap()[0];
            // Box padded by 10px on all sides => at least 60x60!
            assert!(r.width >= 58 && r.height >= 58, "{bstyle:?} got {}x{}", r.width, r.height);
        }

        // 2. KaraokeKind::Outline (\ko): no outline before 500ms, green outline after 500ms.
        let mut ko_st = TextStyle::default();
        ko_st.outline_x = 6.0;
        ko_st.outline_y = 6.0;
        ko_st.outline_color = AssColor::rgba(0, 255, 0, 255);
        ko_st.shadow_x = 0.0;
        ko_st.shadow_y = 0.0;
        let mut ev_ko = make_drawing_event(0, 1000, square_commands(40.0));
        ev_ko.spans[0].karaoke = Some(KaraokeTiming {
            kind: KaraokeKind::Outline,
            start_offset_ms: 500,
            duration_ms: 500,
        });
        let doc_ko = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![ko_st],
            events: vec![ev_ko],
            embedded_fonts: Vec::new(),
        };
        let cues_ko = engine.render_document(&doc_ko, &opts).unwrap();
        assert_eq!(cues_ko.len(), 2);
        assert_eq!(count_color_pixels(&cues_ko[0].regions[0], |p| p[3] > 150 && p[1] > 200 && p[0] < 50), 0);
        assert!(count_color_pixels(&cues_ko[1].regions[0], |p| p[3] > 150 && p[1] > 200 && p[0] < 50) > 200);

        // 3. Complex \fade(255, 0, 255, 0, 400, 600, 1000) (ASS inverted alpha: transparent -> opaque -> transparent)
        let mut f_st = TextStyle::default();
        f_st.outline_x = 0.0;
        f_st.outline_y = 0.0;
        f_st.shadow_x = 0.0;
        f_st.shadow_y = 0.0;
        let mut ev_fade = make_drawing_event(0, 1000, square_commands(40.0));
        ev_fade.fade = Some(FadeEffect::Complex {
            a1: 255,
            a2: 0,
            a3: 255,
            t1: 0,
            t2: 400,
            t3: 600,
            t4: 1000,
        });
        let doc_fade = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![f_st],
            events: vec![ev_fade],
            embedded_fonts: Vec::new(),
        };
        assert!(engine.render_event_at_time(&doc_fade, 0, &opts).unwrap().is_empty());
        let mid_r = &engine.render_event_at_time(&doc_fade, 500, &opts).unwrap()[0];
        let ramp_r = &engine.render_event_at_time(&doc_fade, 200, &opts).unwrap()[0];
        assert!(mean_alpha(mid_r) > 250.0);
        assert!((mean_alpha(ramp_r) - 127.5).abs() < 15.0);
    }

    #[test]
    fn banner_scroll_vtt_box_reveal_and_layer_ordering() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let mut st = TextStyle::default();
        st.outline_x = 0.0;
        st.outline_y = 0.0;
        st.shadow_x = 0.0;
        st.shadow_y = 0.0;

        // 1. Banner scrolling right-to-left moves left as time advances.
        let mut ev_banner = make_drawing_event(0, 2000, square_commands(40.0));
        ev_banner.pos = None;
        ev_banner.effect = EventEffect::Banner {
            delay: 4.0, // 0.25 px/ms
            left_to_right: false,
            fadeaway_width: 20.0,
        };
        let doc_b = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![st.clone()],
            events: vec![ev_banner],
            embedded_fonts: Vec::new(),
        };
        let b1 = &engine.render_event_at_time(&doc_b, 400, &opts).unwrap()[0];
        let b2 = &engine.render_event_at_time(&doc_b, 1200, &opts).unwrap()[0];
        assert!(b2.x < b1.x, "banner R->L should move left: {} -> {}", b1.x, b2.x);

        // 2. ScrollUp moves upward and clips inside [y1, y2].
        let mut ev_scroll = make_drawing_event(0, 2000, square_commands(40.0));
        ev_scroll.pos = None;
        ev_scroll.effect = EventEffect::ScrollUp {
            y1: 50.0,
            y2: 250.0,
            delay: 5.0,
            fadeaway_height: 0.0,
        };
        let doc_s = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![st.clone()],
            events: vec![ev_scroll],
            embedded_fonts: Vec::new(),
        };
        let s1 = &engine.render_event_at_time(&doc_s, 300, &opts).unwrap()[0];
        let s2 = &engine.render_event_at_time(&doc_s, 800, &opts).unwrap()[0];
        assert!(s2.y < s1.y, "scroll up should move upward: {} -> {}", s1.y, s2.y);

        // 3. WebVTT VttBoxLayout (line:10%, position:25%) + reveal_offset_ms discrete boundary!
        let mut ev_vtt = make_drawing_event(0, 1000, square_commands(30.0));
        ev_vtt.pos = None;
        ev_vtt.alignment_override = Some(2);
        ev_vtt.vtt_box = Some(VttBoxLayout {
            size_fraction: 0.5,
            position_fraction: Some(0.25),
            line_fraction: Some(0.10),
        });
        ev_vtt.spans.push(StyledSpan {
            content: SpanContent::Drawing {
                scale: 1,
                commands: square_commands(30.0),
            },
            overrides: Vec::new(),
            transforms: Vec::new(),
            karaoke: None,
            reveal_offset_ms: Some(500),
        });
        let doc_vtt = ParsedTextDocument {
            format: TextFormat::Vtt,
            script_info: ScriptInfo::default(),
            styles: vec![st.clone()],
            events: vec![ev_vtt],
            embedded_fonts: Vec::new(),
        };
        let vtt_cues = engine.render_document(&doc_vtt, &opts).unwrap();
        assert_eq!(vtt_cues.len(), 2, "VTT reveal_offset_ms should split at 500ms");
        assert!(vtt_cues[0].regions[0].y < 80, "line:10% should be near top, got y={}", vtt_cues[0].regions[0].y);
        assert!(vtt_cues[1].regions[0].width > vtt_cues[0].regions[0].width + 15);

        // 4. ASS layer ascending sort order (layer 1 before layer 5 even if reversed in doc.events).
        let mut ev_top = make_drawing_event(0, 1000, square_commands(30.0));
        ev_top.layer = 5;
        ev_top.spans[0].overrides = vec![OverrideOp::PrimaryColor([0, 0, 255])];
        let mut ev_bot = make_drawing_event(0, 1000, square_commands(30.0));
        ev_bot.layer = 1;
        ev_bot.spans[0].overrides = vec![OverrideOp::PrimaryColor([255, 0, 0])];
        let doc_layers = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![st],
            events: vec![ev_top, ev_bot],
            embedded_fonts: Vec::new(),
        };
        let layer_regs = engine.render_event_at_time(&doc_layers, 100, &opts).unwrap();
        assert_eq!(layer_regs.len(), 2);
        // First region must be layer 1 (red), second must be layer 5 (blue).
        assert!(count_color_pixels(&layer_regs[0], |p| p[3] > 200 && p[0] > 200 && p[2] < 50) > 500);
        assert!(count_color_pixels(&layer_regs[1], |p| p[3] > 200 && p[2] > 200 && p[0] < 50) > 500);
    }

    #[test]
    fn scaled_border_and_shadow_and_embedded_fonts_and_animated_clip() {
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 1280,
            screen_height: 720,
            ..Default::default()
        };

        // 1. ScaledBorderAndShadow: PlayRes 320x180 -> 4x screen scale.
        //    With scaled=true, bord=5 => 20px border (+40px width).
        //    With scaled=false (no LayoutRes), bord=5 => 5px border (+10px width).
        let mut st = TextStyle::default();
        st.outline_x = 5.0;
        st.outline_y = 5.0;
        st.shadow_x = 0.0;
        st.shadow_y = 0.0;
        let ev = make_drawing_event(0, 1000, square_commands(20.0));
        let doc_scaled = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(320.0),
                play_res_y: Some(180.0),
                scaled_border_and_shadow: true,
                ..Default::default()
            },
            styles: vec![st.clone()],
            events: vec![ev.clone()],
            embedded_fonts: Vec::new(),
        };
        let doc_unscaled = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(320.0),
                play_res_y: Some(180.0),
                scaled_border_and_shadow: false,
                ..Default::default()
            },
            styles: vec![st],
            events: vec![ev],
            embedded_fonts: Vec::new(),
        };
        let r_scaled = &engine.render_event_at_time(&doc_scaled, 100, &opts).unwrap()[0];
        let r_unscaled = &engine.render_event_at_time(&doc_unscaled, 100, &opts).unwrap()[0];
        assert!(
            r_scaled.width > r_unscaled.width + 20,
            "scaled border {} should be much wider than unscaled {}",
            r_scaled.width,
            r_unscaled.width
        );

        // 2. \t animated rect clip smoothly shrinks visible region over time.
        let mut st_no_bord = TextStyle::default();
        st_no_bord.outline_x = 0.0;
        st_no_bord.outline_y = 0.0;
        st_no_bord.shadow_x = 0.0;
        st_no_bord.shadow_y = 0.0;
        let mut ev_aclip = make_drawing_event(0, 1000, square_commands(100.0));
        ev_aclip.clip = Some(ClipSpec {
            inverse: false,
            shape: ClipShape::Rect {
                x1: 100.0,
                y1: 100.0,
                x2: 200.0,
                y2: 200.0,
            },
        });
        ev_aclip.spans[0].transforms.push(AnimatedTransform {
            t1_ms: Some(0),
            t2_ms: Some(1000),
            accel: 1.0,
            ops: vec![OverrideOp::Clip(ClipSpec {
                inverse: false,
                shape: ClipShape::Rect {
                    x1: 100.0,
                    y1: 100.0,
                    x2: 120.0,
                    y2: 200.0,
                },
            })],
        });
        let doc_aclip = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![st_no_bord],
            events: vec![ev_aclip],
            embedded_fonts: Vec::new(),
        };
        let opts_640 = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let c0 = &engine.render_event_at_time(&doc_aclip, 0, &opts_640).unwrap()[0];
        let c500 = &engine.render_event_at_time(&doc_aclip, 500, &opts_640).unwrap()[0];
        let c1000 = &engine.render_event_at_time(&doc_aclip, 999, &opts_640).unwrap()[0];
        assert!(c0.width > c500.width && c500.width > c1000.width);

        // 3. Embedded font renders text even when `engine.font_count() == 0`!
        if let Some(ttf) = find_system_ttf() {
            assert_eq!(engine.font_count(), 0);
            let mut doc_emb = plain_cues_to_document(
                &[PlainTextCue {
                    start_ms: 0,
                    end_ms: 1000,
                    text: "Embedded Font".to_string(),
                    style: None,
                    forced: false,
                }],
                &opts_640,
            );
            doc_emb.embedded_fonts.push(EmbeddedFont {
                name: "EmbeddedSans.ttf".to_string(),
                data: ttf,
            });
            let emb_cues = engine.render_document(&doc_emb, &opts_640).unwrap();
            assert_eq!(emb_cues.len(), 1);
            assert!(count_opaque_pixels(&emb_cues[0].regions[0]) > 200);
        }
    }

    fn max_region_rgba_delta(a: &EncodeRegion, b: &EncodeRegion) -> u8 {
        assert_eq!(
            (a.x, a.y, a.width, a.height),
            (b.x, b.y, b.width, b.height),
            "region geometry mismatch: ({},{},{}x{}) vs ({},{},{}x{})",
            a.x,
            a.y,
            a.width,
            a.height,
            b.x,
            b.y,
            b.width,
            b.height
        );
        let (PixelBuffer::Rgba(pa), PixelBuffer::Rgba(pb)) = (&a.pixels, &b.pixels) else {
            panic!("expected RGBA regions");
        };
        assert_eq!(pa.len(), pb.len());
        pa.iter()
            .zip(pb.iter())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0)
    }

    fn assert_document_matches_point_in_time(
        engine: &mut TextSubtitleEngine,
        doc: &ParsedTextDocument,
        opts: &TextRenderOptions,
        max_allowed_delta: u8,
    ) -> Vec<EncodeCue> {
        let cues = engine.render_document(doc, opts).unwrap();
        assert!(!cues.is_empty(), "expected non-empty cues");
        let mut worst_delta = 0u8;
        for cue in &cues {
            assert!(cue.end_ms > cue.start_ms);
            assert!(cue.fade.is_none(), "expected discrete frames for parity check");
            let mid_t = cue.start_ms + (cue.end_ms - cue.start_ms) / 2;
            let ref_regions = engine.render_event_at_time(doc, mid_t, opts).unwrap();
            assert_eq!(
                cue.regions.len(),
                ref_regions.len(),
                "region count mismatch at t={mid_t}ms (cue {}..{})",
                cue.start_ms,
                cue.end_ms
            );
            for (r_cached, r_ref) in cue.regions.iter().zip(ref_regions.iter()) {
                let d = max_region_rgba_delta(r_cached, r_ref);
                worst_delta = worst_delta.max(d);
            }
        }
        assert!(
            worst_delta <= max_allowed_delta,
            "pixel parity exceeded: worst_delta={worst_delta} > {max_allowed_delta}"
        );
        cues
    }

    #[test]
    fn anim_cache_exact_parity_fade_clamped_and_complex_plateau() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 2.0;
        style.outline_y = 2.0;
        style.shadow_x = 2.0;
        style.shadow_y = 2.0;

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            animation_fps: Some(24.0),
            optimize_simple_fade: false,
            ..Default::default()
        };

        // 1. \fad(500,500) over 4000ms: plateau [500,3500) collapses to 1 frame -> 25 cues total.
        let mut ev_fad = make_drawing_event(0, 4000, square_commands(60.0));
        ev_fad.fade = Some(FadeEffect::Simple {
            fade_in_ms: 500,
            fade_out_ms: 500,
        });
        let doc_fad = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_fad],
            embedded_fonts: Vec::new(),
        };
        let cues_fad = assert_document_matches_point_in_time(&mut engine, &doc_fad, &opts, 0);
        assert_eq!(cues_fad.len(), 25, "expected 12 + 1 plateau + 12 = 25 cues");

        // 2. Clamped \fad(500,500) over 600ms (fade_in + fade_out > duration).
        let mut ev_clamped = make_drawing_event(0, 600, square_commands(60.0));
        ev_clamped.fade = Some(FadeEffect::Simple {
            fade_in_ms: 500,
            fade_out_ms: 500,
        });
        let doc_clamped = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_clamped],
            embedded_fonts: Vec::new(),
        };
        let cues_clamped =
            assert_document_matches_point_in_time(&mut engine, &doc_clamped, &opts, 0);
        assert!(cues_clamped.len() >= 10);

        // 3. Complex \fade(255, 0, 255, 0, 500, 3500, 4000) with hold plateau [500, 3500).
        let mut ev_complex = make_drawing_event(0, 4000, square_commands(60.0));
        ev_complex.fade = Some(FadeEffect::Complex {
            a1: 255,
            a2: 0,
            a3: 255,
            t1: 0,
            t2: 500,
            t3: 3500,
            t4: 4000,
        });
        let doc_complex = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev_complex],
            embedded_fonts: Vec::new(),
        };
        let cues_complex =
            assert_document_matches_point_in_time(&mut engine, &doc_complex, &opts, 0);
        assert_eq!(cues_complex.len(), 25);
    }

    #[test]
    fn anim_cache_exact_parity_partial_offscreen_move_blur_rot_banner_scroll() {
        let mut engine = TextSubtitleEngine::new();
        let mut style = TextStyle::default();
        style.outline_x = 3.0;
        style.outline_y = 3.0;
        style.shadow_x = 2.0;
        style.shadow_y = 2.0;

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            animation_fps: Some(12.0),
            optimize_simple_fade: false,
            ..Default::default()
        };

        // 1. Partial offscreen \move with \blur2 + \frz25 starting at x=-80, crossing 0..640, exiting at x=720.
        let mut ev_move = make_drawing_event(0, 2000, square_commands(100.0));
        ev_move.pos = None;
        ev_move.alignment_override = Some(5);
        ev_move.move_effect = Some(MoveEffect {
            x1: -80.0,
            y1: 180.0,
            x2: 720.0,
            y2: 180.0,
            t1: Some(0),
            t2: Some(2000),
        });
        ev_move.spans[0].overrides = vec![OverrideOp::Blur(2.0), OverrideOp::RotateZ(25.0)];
        assert_eq!(classify_event(&ev_move), EventAnimKind::PureMove);
        let doc_move = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_move],
            embedded_fonts: Vec::new(),
        };
        // \frz25 + \blur2 may differ by at most 1 LSB (f32 ULP rounding of `org_x + rotated_dx`).
        let cues_move = assert_document_matches_point_in_time(&mut engine, &doc_move, &opts, 1);
        // Verify it actually entered from left (x==0), moved across, and clipped on right.
        assert!(cues_move.iter().any(|c| c.regions[0].x == 0));
        assert!(cues_move
            .iter()
            .any(|c| c.regions[0].x + c.regions[0].width == 640));

        // 2. \move with fixed screen \org -> must classify as Dynamic and match 0-delta.
        let mut ev_org_move = make_drawing_event(0, 1000, square_commands(50.0));
        ev_org_move.pos = None;
        ev_org_move.origin = Some((320.0, 180.0));
        ev_org_move.move_effect = Some(MoveEffect {
            x1: 100.0,
            y1: 100.0,
            x2: 500.0,
            y2: 200.0,
            t1: None,
            t2: None,
        });
        ev_org_move.spans[0].overrides = vec![OverrideOp::RotateZ(20.0)];
        assert_eq!(classify_event(&ev_org_move), EventAnimKind::Dynamic);
        let doc_org = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_org_move],
            embedded_fonts: Vec::new(),
        };
        assert_document_matches_point_in_time(&mut engine, &doc_org, &opts, 0);

        // 3. Banner with fadeaway_width + ScrollUp with fadeaway_height.
        let mut ev_banner = make_drawing_event(0, 1500, square_commands(60.0));
        ev_banner.pos = None;
        ev_banner.effect = EventEffect::Banner {
            delay: 2.0,
            left_to_right: true,
            fadeaway_width: 80.0,
        };
        assert_eq!(classify_event(&ev_banner), EventAnimKind::PureMove);

        let mut ev_scroll = make_drawing_event(0, 1500, square_commands(50.0));
        ev_scroll.pos = None;
        ev_scroll.effect = EventEffect::ScrollUp {
            y1: 40.0,
            y2: 320.0,
            delay: 4.0,
            fadeaway_height: 40.0,
        };
        assert_eq!(classify_event(&ev_scroll), EventAnimKind::PureMove);

        let doc_eff = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev_banner, ev_scroll],
            embedded_fonts: Vec::new(),
        };
        assert_document_matches_point_in_time(&mut engine, &doc_eff, &opts, 0);
    }

    #[test]
    fn anim_cache_exact_parity_t_rect_clip_iclip_and_multi_cue_overlap() {
        let mut engine = TextSubtitleEngine::new();
        if let Some(ttf) = find_system_ttf() {
            engine.add_font_data(ttf);
        }
        let mut style = TextStyle::default();
        style.outline_x = 2.0;
        style.outline_y = 2.0;
        style.shadow_x = 1.0;
        style.shadow_y = 1.0;

        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            animation_fps: Some(12.0),
            optimize_simple_fade: false,
            ..Default::default()
        };

        // 1. \t(\clip) and \t(\iclip) with hold plateau [1000, 2000).
        let mut ev_clip = make_drawing_event(0, 2000, square_commands(120.0));
        ev_clip.clip = Some(ClipSpec {
            inverse: false,
            shape: ClipShape::Rect {
                x1: 100.0,
                y1: 100.0,
                x2: 110.0,
                y2: 220.0,
            },
        });
        ev_clip.spans[0].transforms.push(AnimatedTransform {
            t1_ms: Some(0),
            t2_ms: Some(1000),
            accel: 1.0,
            ops: vec![OverrideOp::Clip(ClipSpec {
                inverse: false,
                shape: ClipShape::Rect {
                    x1: 100.0,
                    y1: 100.0,
                    x2: 220.0,
                    y2: 220.0,
                },
            })],
        });
        assert_eq!(classify_event(&ev_clip), EventAnimKind::PureRectClip);

        let mut ev_iclip = make_drawing_event(0, 2000, square_commands(100.0));
        ev_iclip.pos = Some((300.0, 100.0));
        ev_iclip.clip = Some(ClipSpec {
            inverse: true,
            shape: ClipShape::Rect {
                x1: 310.0,
                y1: 110.0,
                x2: 320.0,
                y2: 190.0,
            },
        });
        ev_iclip.spans[0].transforms.push(AnimatedTransform {
            t1_ms: Some(0),
            t2_ms: Some(1000),
            accel: 1.0,
            ops: vec![OverrideOp::Clip(ClipSpec {
                inverse: true,
                shape: ClipShape::Rect {
                    x1: 310.0,
                    y1: 110.0,
                    x2: 380.0,
                    y2: 190.0,
                },
            })],
        });
        assert_eq!(classify_event(&ev_iclip), EventAnimKind::PureRectClip);

        let doc_clips = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style.clone()],
            events: vec![ev_clip, ev_iclip],
            embedded_fonts: Vec::new(),
        };
        let cues_clips = assert_document_matches_point_in_time(&mut engine, &doc_clips, &opts, 0);
        // [0, 1000) at 12fps = 12 frames, [1000, 2000) plateau = 1 frame => 13 cues!
        assert_eq!(cues_clips.len(), 13);

        // 2. Simultaneous multi-cue bad condition:
        //    Static auto-positioned top sign + fading bottom cue + colliding second bottom cue
        //    + moving cue + \kf karaoke sweep cue!
        let mut ev_top = make_drawing_event(0, 2000, square_commands(30.0));
        ev_top.layer = 0;
        ev_top.pos = None;
        ev_top.alignment_override = Some(8);
        ev_top.spans[0].overrides = vec![OverrideOp::PrimaryColor([0, 255, 255])];

        let mut ev_bot_fad = make_drawing_event(0, 2000, square_commands(40.0));
        ev_bot_fad.layer = 1;
        ev_bot_fad.pos = None;
        ev_bot_fad.alignment_override = Some(2);
        ev_bot_fad.fade = Some(FadeEffect::Simple {
            fade_in_ms: 400,
            fade_out_ms: 400,
        });
        ev_bot_fad.spans[0].overrides = vec![OverrideOp::PrimaryColor([255, 255, 0])];

        let mut ev_bot_collide = make_drawing_event(300, 1700, square_commands(40.0));
        ev_bot_collide.layer = 2;
        ev_bot_collide.pos = None;
        ev_bot_collide.alignment_override = Some(2);
        ev_bot_collide.spans[0].overrides = vec![OverrideOp::PrimaryColor([255, 0, 255])];

        let mut ev_mov = make_drawing_event(0, 2000, square_commands(35.0));
        ev_mov.layer = 3;
        ev_mov.pos = None;
        ev_mov.move_effect = Some(MoveEffect {
            x1: -20.0,
            y1: 160.0,
            x2: 650.0,
            y2: 160.0,
            t1: Some(200),
            t2: Some(1800),
        });
        ev_mov.fade = Some(FadeEffect::Simple {
            fade_in_ms: 300,
            fade_out_ms: 300,
        });

        let mut ev_kf = make_drawing_event(500, 1500, square_commands(80.0));
        ev_kf.layer = 4;
        ev_kf.pos = Some((260.0, 60.0));
        ev_kf.spans[0].karaoke = Some(KaraokeTiming {
            kind: KaraokeKind::Fill,
            start_offset_ms: 0,
            duration_ms: 1000,
        });

        let doc_multi = ParsedTextDocument {
            format: TextFormat::Ass,
            script_info: ScriptInfo {
                play_res_x: Some(640.0),
                play_res_y: Some(360.0),
                ..Default::default()
            },
            styles: vec![style],
            events: vec![ev_top, ev_bot_fad, ev_bot_collide, ev_mov, ev_kf],
            embedded_fonts: Vec::new(),
        };
        assert_document_matches_point_in_time(&mut engine, &doc_multi, &opts, 0);
    }

    #[test]
    fn fallback_priority_embedded_beats_system_and_no_eager_face_loading() {
        let Some(ttf) = find_system_ttf() else {
            return;
        };

        // 1. Embedded font reuse across repeated `render_event_at_time` avoids re-cloning.
        let mut engine = TextSubtitleEngine::new();
        let opts = TextRenderOptions {
            screen_width: 640,
            screen_height: 360,
            ..Default::default()
        };
        let mut doc = plain_cues_to_document(
            &[PlainTextCue {
                start_ms: 0,
                end_ms: 1000,
                text: "Embedded Cache Reuse".to_string(),
                style: None,
                forced: false,
            }],
            &opts,
        );
        doc.embedded_fonts.push(EmbeddedFont {
            name: "Emb.ttf".to_string(),
            data: ttf.clone(),
        });
        let _ = engine.render_event_at_time(&doc, 100, &opts).unwrap();
        let ptr1 = Arc::as_ptr(&engine.font_store.embedded_fonts_cache.as_ref().unwrap().sources[0].1);
        let _ = engine.render_event_at_time(&doc, 500, &opts).unwrap();
        let ptr2 = Arc::as_ptr(&engine.font_store.embedded_fonts_cache.as_ref().unwrap().sources[0].1);
        assert_eq!(ptr1, ptr2, "embedded font Arc should be reused without re-cloning");

        // 2. Embedded face beats engine face on identical style/weight during fallback resolution.
        engine.add_font_data(ttf);
        {
            let mut resolver = engine.font_store.make_resolver(&doc.embedded_fonts, &[]);
            let dummy_pref = MatchedFace {
                key: FontKey::Engine(FontId::dummy()),
                faux_bold: false,
                faux_italic: false,
            };
            let matched = resolver.resolve_for_char('A', dummy_pref, 400, false, &[]);
            assert!(
                matches!(matched.key, FontKey::Embedded(_)),
                "embedded face must win over engine face at equal weight/italic, got {:?}",
                matched.key
            );
        }

        // 3. System-font fallback OOM regression guard: probing fallback chars must NOT load
        //    every system face into `face_cache`!
        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        {
            let mut sys_engine = TextSubtitleEngine::new();
            sys_engine.load_system_fonts();
            let total_faces = sys_engine.font_count();
            if total_faces > 50 {
                let cues = sys_engine
                    .render_plain_cues(
                        &[PlainTextCue {
                            start_ms: 0,
                            end_ms: 1000,
                            text: "Hello ♪ 世界".to_string(),
                            style: None,
                            forced: false,
                        }],
                        &opts,
                    )
                    .unwrap();
                assert_eq!(cues.len(), 1);
                let loaded_faces = sys_engine.font_store.face_cache.len();
                assert!(
                    loaded_faces <= 10,
                    "fallback loaded {loaded_faces}/{total_faces} faces; must only load winning faces!"
                );

                // 4. `.ttc` / multi-face file deduplication: loading two faces from the same
                //    `FontSource::File(path)` must share a single `Arc` buffer (`Arc::ptr_eq`).
                let mut by_path: HashMap<std::path::PathBuf, Vec<FontId>> = HashMap::new();
                for face in sys_engine.font_store.db.faces() {
                    if let FontSource::File(path) = &face.source {
                        by_path.entry(path.clone()).or_default().push(face.id);
                    }
                }
                if let Some((_path, ids)) = by_path.into_iter().find(|(_, ids)| ids.len() >= 2) {
                    let mut resolver = sys_engine.font_store.make_resolver(&[], &[]);
                    let ptr_a = {
                        let f = resolver.get_face(FontKey::Engine(ids[0])).unwrap();
                        Arc::as_ptr(&f.data) as *const ()
                    };
                    let ptr_b = {
                        let f = resolver.get_face(FontKey::Engine(ids[1])).unwrap();
                        Arc::as_ptr(&f.data) as *const ()
                    };
                    assert_eq!(
                        ptr_a, ptr_b,
                        "multiple faces in one font collection file must share one Arc buffer"
                    );
                }

                // 5. Fallback style/weight priority: requesting italic or bold must prefer a
                //    matching italic/bold face over a mismatched weight/style face.
                {
                    let mut resolver = sys_engine.font_store.make_resolver(&[], &[]);
                    let dummy_pref = MatchedFace {
                        key: FontKey::Engine(FontId::dummy()),
                        faux_bold: false,
                        faux_italic: false,
                    };
                    let matched_bold = resolver.resolve_for_char('A', dummy_pref, 700, false, &[]);
                    let matched_italic = resolver.resolve_for_char('A', dummy_pref, 400, true, &[]);
                    let FontKey::Engine(bold_id) = matched_bold.key else {
                        panic!("expected engine face");
                    };
                    let FontKey::Engine(ital_id) = matched_italic.key else {
                        panic!("expected engine face");
                    };
                    let bold_info = sys_engine.font_store.db.face(bold_id).unwrap();
                    let ital_info = sys_engine.font_store.db.face(ital_id).unwrap();
                    assert!(
                        bold_info.weight.0 >= 600,
                        "bold fallback should prefer bold weight, got {}",
                        bold_info.weight.0
                    );
                    assert!(
                        matches!(ital_info.style, FontStyle::Italic | FontStyle::Oblique),
                        "italic fallback should prefer italic/oblique style, got {:?}",
                        ital_info.style
                    );
                }
            }
        }
    }
}
