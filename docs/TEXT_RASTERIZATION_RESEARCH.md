# Pure-Rust Text Shaping, Font Rasterization, and Text-Subtitle Rendering Research for `libbitsub-core`

**Target crate:** `libbitsub-core` (`edition = "2024"`, `rust-version = "1.85"`, `license = "MIT"`)  
**Targets:** Native Rust (`x86_64`/`aarch64` Linux, macOS, Windows) and `wasm32-unknown-unknown` (`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`, plus pure WebAssembly MVP build `pkg-compat/` via Binaryen).  
**Existing core dependencies:** `byteorder = "1.5.0"`, `memchr = "2.8.0"`, `miniz_oxide = "0.9.1"` ([crates/core/Cargo.toml](../crates/core/Cargo.toml)).  
**Output contract:** `RenderResult { screen_width, screen_height, compositions: Vec<RenderComposition { x, y, width, height, rgba }> }` (unpremultiplied RGBA pixel buffers positioned on a virtual screen; see [src/lib.rs](../src/lib.rs)).

---

## 1. Pure-Rust Font Shaping & Rasterization Crates on `wasm32-unknown-unknown`

All crate versions, MSRVs, licenses, feature flags, and dependency counts below were verified directly against the [crates.io API](https://crates.io/api/v1/crates) and each repository's upstream `Cargo.toml` and source code.

### 1.1 Crate Comparison Matrix

| Crate | Latest Version | MSRV (`rust-version`) | License | Direct Normal Deps | `no_std` / `wasm32` (No `std::fs`) | Complex Shaping (BiDi, Arabic, Thai, Indic, CJK) | Glyph Outline / Stroke Support | Rough Release WASM Footprint (`opt-level = "z"`, `lto`) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **`cosmic-text`** | `0.19.0` (`0.17.0` last ≤ 1.85) | **`1.89`** (`1.80` on `0.17.0`) | `MIT OR Apache-2.0` | 14 req + 8 opt | Yes (`default-features = false, features = ["no_std", "swash"]`) | Full (OpenType/AAT via `harfrust`, BiDi via `unicode-bidi`, UAX #14 via `unicode-linebreak`, script fallback) | Indirect: `SwashCache::get_outline_commands` → `zeno` stroke or `tiny-skia` | ~600–900 KiB uncompressed (~250–380 KiB gzip) |
| **`parley`** | `0.14.0` (`0.7.0` last ≤ 1.85) | **`1.96`** (`1.83` on `0.7.0`) | `Apache-2.0 OR MIT` | 6 req + 1 opt (pulls `parley_engine`, `fontique`, `harfrust`, `icu_*`) | Yes (`default-features = false, features = ["std"]` or `["libm"]`, disabling `system`) | Full (OpenType via `harfrust`, ICU4X properties/normalizer/segmenter; optional `complex_scripts` dictionary breaks) | Layout only — requires external rasterizer (`swash`, `zeno`, `tiny-skia`, or `vello_cpu`) | ~900 KiB–1.6+ MiB uncompressed (ICU4X `compiled_data` tables add substantial data; `complex_scripts` adds dictionary data) |
| **`harfrust`** | `0.16.2` | **`1.85`** | `MIT` | 5 req + 5 opt (`read-fonts`, `bitflags`, `bytemuck`, `smallvec`, `yoke`) | Yes (`default-features = false, features = ["libm"]` or `["std"]`) | Full HarfBuzz 15.2.0 OpenType/AAT shaper; built-in compact UCD table when `icu` feature is off | Shaper only (outputs glyph IDs + advances/offsets) | ~250–400 KiB uncompressed (with built-in `ucd_table.rs`, `icu` off) |
| **`rustybuzz`** | `0.20.1` (superseded by `harfrust`, last updated 2024-11-12) | None | `MIT` | 10 req + 1 opt (`ttf-parser`, `unicode-*`) | Yes (`default-features = false`) | Full HarfBuzz port (older HarfBuzz snapshot than `harfrust`) | Shaper only | ~250–350 KiB uncompressed |
| **`skrifa`** | `0.50.0` | **`1.85`** | `MIT OR Apache-2.0` | 5 req + 1 opt (`read-fonts`, `bytemuck`, `once_cell`, `smallvec`, `yoke`) | Yes (`default-features = false, features = ["libm"]` or `["std"]`) | Font parsing, metrics, variations, hinted outline extraction (`OutlineGlyph`) — no shaping | Outputs outline paths (`OutlinePen`) for `zeno` / `tiny-skia` | ~120–200 KiB uncompressed (shared with `harfrust` via `read-fonts`) |
| **`swash`** | `0.2.11` | None (ed. 2021; `skrifa >=0.31.1, <=0.50`) | `Apache-2.0 OR MIT` | 1 req (`skrifa`) + 3 opt (`zeno`, `yazi`, `core_maths`) | Yes (`default-features = false, features = ["libm", "scale", "render"]` or `["std", ...]`) | Built-in OpenType/AAT complex shaper (`swash::shape`), no BiDi/line-breaking (caller itemizes) | **Direct**: `Render::style(zeno::Style::Stroke(...))`, `transform(...)`, `embolden(...)` | ~200–350 KiB uncompressed (including `skrifa` + `zeno`) |
| **`fontdb`** | `0.24.0` | **`1.71`** | `MIT` | 3 req (`log`, `slotmap`, `tinyvec`) + 2 opt (`memmap2`, `fontconfig-parser`) | Yes (`default-features = false`, no `fs`/`memmap`/`fontconfig`) | Font database + CSS-like family/weight/style matching only (no shaping or fallback) | N/A | ~30–60 KiB uncompressed |
| **`ab_glyph`** | `0.2.33` | None | `Apache-2.0` | 2 req (`ab_glyph_rasterizer`, `owned_ttf_parser`) + 1 opt (`libm`) | Yes (`default-features = false, features = ["libm"]` or `["std"]`) | **None** (1:1 `char`→`GlyphId` + basic `kern` table; breaks Arabic, Thai, Indic, combining marks, ligatures) | Filled glyph coverage; raw curves available via `ttf-parser::OutlineBuilder` | ~50–90 KiB uncompressed |
| **`fontdue`** | `0.9.5` | None | `MIT OR Apache-2.0 OR Zlib` | 1 req (`ttf-parser`) + 2 opt (`hashbrown`, `rayon`) | Yes (`default-features = false` + `alloc`, no `parallel`) | **None** (basic horizontal layout + `kern` only; no GSUB/GPOS complex shaping or BiDi) | Filled glyph alpha bitmaps only (does not expose strokeable vector paths) | ~45–80 KiB uncompressed |
| **`zeno`** | `0.3.3` | None | `Apache-2.0 OR MIT` | 0 req + 1 opt (`libm`) | Yes (`default-features = false, features = ["eval", "libm"]`) | N/A (2D path rasterizer) | **Fill + Stroke** (`Stroke::new(w).join(...).cap(...)`), `Transform`, alpha masks | ~25–50 KiB uncompressed (already bundled inside `swash`) |
| **`tiny-skia`** | `0.12.0` | None | **`BSD-3-Clause`** | 6 req + 1 opt (`png`) | Yes (`default-features = false, features = ["no-std-float"]` or `["std"]`) | N/A (2D CPU vector canvas) | **Fill + Stroke**, clip paths/masks, Porter-Duff blending, transforms | ~150–250 KiB uncompressed |
| **`vello_cpu`** | `0.5.0` | **`1.89`** | `Apache-2.0 OR MIT` | 5 req (`fearless_simd`, `vello_common`, ...) + 6 opt | Yes (`default-features = false, features = ["libm", "u8_pipeline"]`) | N/A (2D CPU vector/glyph renderer; `glifo` optional) | Full 2D paths, strokes, clips, masks, filters/blur, blend modes | ~350–600 KiB uncompressed (SIMD/strip pipeline overhead) |

**Primary sources:**
- `cosmic-text`: [Cargo.toml](https://github.com/pop-os/cosmic-text/blob/main/Cargo.toml), [src/font/system.rs](https://github.com/pop-os/cosmic-text/blob/main/src/font/system.rs), [src/swash.rs](https://github.com/pop-os/cosmic-text/blob/main/src/swash.rs)
- `parley` / `parley_engine` / `fontique`: [parley/Cargo.toml](https://github.com/linebender/parley/blob/main/parley/Cargo.toml), [parley_engine/Cargo.toml](https://github.com/linebender/parley/blob/main/parley_engine/Cargo.toml), [crates.io/crates/parley](https://crates.io/crates/parley)
- `harfrust`: [Cargo.toml](https://github.com/harfbuzz/harfrust/blob/main/Cargo.toml), [harfrust/Cargo.toml](https://github.com/harfbuzz/harfrust/blob/main/harfrust/Cargo.toml), [src/unicode/mod.rs](https://github.com/harfbuzz/harfrust/blob/main/harfrust/src/unicode/mod.rs)
- `swash`: [Cargo.toml](https://github.com/dfrg/swash/blob/main/Cargo.toml), [src/scale/mod.rs](https://github.com/dfrg/swash/blob/main/src/scale/mod.rs), [src/shape/mod.rs](https://github.com/dfrg/swash/blob/main/src/shape/mod.rs)
- `skrifa`: [crates.io/crates/skrifa](https://crates.io/crates/skrifa), [googlefonts/fontations](https://github.com/googlefonts/fontations)
- `fontdb`: [Cargo.toml](https://github.com/RazrFalcon/fontdb/blob/main/Cargo.toml), [src/lib.rs](https://github.com/RazrFalcon/fontdb/blob/main/src/lib.rs)
- `ab_glyph`: [glyph/Cargo.toml](https://github.com/alexheretic/ab-glyph/blob/main/glyph/Cargo.toml), [glyph/src/lib.rs](https://github.com/alexheretic/ab-glyph/blob/main/glyph/src/lib.rs)
- `fontdue`: [Cargo.toml](https://github.com/mooman219/fontdue/blob/main/Cargo.toml), [src/font.rs](https://github.com/mooman219/fontdue/blob/main/src/font.rs)
- `zeno`: [Cargo.toml](https://github.com/dfrg/zeno/blob/main/Cargo.toml), [src/lib.rs](https://github.com/dfrg/zeno/blob/main/src/lib.rs)
- `tiny-skia`: [Cargo.toml](https://github.com/linebender/tiny-skia/blob/main/Cargo.toml), [crates.io/crates/tiny-skia](https://crates.io/crates/tiny-skia)
- `vello_cpu`: [crates.io/crates/vello_cpu](https://crates.io/crates/vello_cpu), [linebender/vello](https://github.com/linebender/vello)

### 1.2 Critical Technical Findings per Stack

#### A. `cosmic-text` (`0.19.0`)
- **Migration off `rustybuzz`:** `cosmic-text` replaced `rustybuzz` + `ttf-parser` with `harfrust` (`^0.5.0`) + `skrifa` (`>=0.40, <=0.44`) + `fontdb` (`^0.23`/`0.24`) + `swash` (`^0.2.6`/`0.2.10`).
- **MSRV Conflict:** `cosmic-text 0.17.1` through `0.19.0` require **`rust-version = "1.89"`**, which exceeds `libbitsub-core`'s current `rust-version = "1.85"`. The newest release meeting MSRV 1.85 is `0.17.0` (MSRV `1.80`, released 2026-01-29). Alternatively, bumping `libbitsub`'s MSRV to `1.89` unlocks `0.19.0`.
- **WASM / No-FS configuration:** Default features are `["std", "swash", "fontconfig"]`, and its `std` feature enables `fontdb/memmap`, `fontdb/std`, and `sys-locale`.
  - On `wasm32-unknown-unknown`, `FontSystem::new()` calls `db.load_system_fonts()` (gated on `fontdb/fs`, which is a no-op on wasm32), and `sys-locale` requires the `wasm-web` (`sys-locale/js`) feature if used.
  - To completely avoid `std::fs`, `memmap2`, `fontconfig-parser`, and `sys-locale` on WASM, enable `default-features = false, features = ["no_std", "swash"]` and construct via `FontSystem::new_with_locale_and_db("en-US".into(), db)` where the caller populates `db.load_font_data(bytes.to_vec())`.
- **Outline / Stroke caveat:** `cosmic-text`'s `SwashCache::get_image` only rasterizes **filled** glyphs (`Render::new(&[ColorOutline, ColorBitmap, Outline]).format(Format::Alpha)`). However, `cosmic-text` exposes `SwashCache::get_outline_commands` (calling `swash_outline_commands` in [src/swash.rs](https://github.com/pop-os/cosmic-text/blob/main/src/swash.rs)) returning `&[swash::zeno::Command]`, which can be passed straight to `zeno::Mask::new(commands).style(Style::Stroke(...))` for subtitle outlines!
- **ASS caveat:** `cosmic-text`'s `Buffer` is designed for general UI/editor text layout (CSS-style line wrapping, fixed-height lines). ASS-specific features (`WrapStyle` 0/3 balanced wrapping, `\fscx`/`\fscy` anisotropic scaling, `\frz` rotation, `\fax`/`\fay` shear, `\fsp` letter spacing, `\p1` vector drawings) require bypassing `Buffer::draw` and using the layout runs or building a subtitle-specific line wrapper on top of `harfrust`/`swash`.

#### B. Linebender Stack (`parley` + `fontique` + `harfrust` + `skrifa` + `vello_cpu`)
- **MSRV Dealbreaker for `1.85`:** `parley 0.14.0` and `fontique 0.14.0` require **`rust-version = "1.96"`** (`parley 0.8.0–0.13.0` require `1.88`; last ≤ 1.85 was `0.7.0` at `1.83`). `vello_cpu 0.5.0` requires **`1.89`**.
- **WASM Data Bloat:** Unlike `harfrust` standalone (which defaults to a compact built-in `ucd_table.rs` when `icu` is disabled), `parley_engine` unconditionally depends on `icu_normalizer`, `icu_properties`, and `icu_segmenter` with `features = ["compiled_data"]` ([parley_engine/Cargo.toml](https://github.com/linebender/parley/blob/main/parley_engine/Cargo.toml)). That embeds ICU4X compiled Unicode/segmentation data tables directly into the WASM module, making it the heaviest option for `libbitsub`'s `pkg/` and `pkg-compat/` budgets.
- **No built-in rasterizer in `parley`:** `parley` only computes layout; rasterization still requires `swash`, `zeno`, `tiny-skia`, or `vello_cpu`.
- **`vello_cpu` on `pkg-compat/` (WASM MVP):** `vello_cpu` relies on `fearless_simd` (which compiles scalar fallbacks when SIMD is absent, but adds binary size and requires MSRV `1.89`).

#### C. Composable Low-Level Stack (`harfrust` + `skrifa` + `swash` + `zeno` + `fontdb` + `unicode-bidi` + `unicode-linebreak`) — **OR `swash` Alone**
- **100% MSRV `1.85` & `MIT`/`Apache-2.0` Compatible:**
  - `harfrust 0.16.2` (`MIT`, MSRV `1.85`, `no_std` + `libm`, built-in UCD table without ICU4X)
  - `skrifa 0.50.0` (`MIT OR Apache-2.0`, MSRV `1.85`, shared `read-fonts` with `harfrust`)
  - `swash 0.2.11` (`Apache-2.0 OR MIT`, depends on `skrifa` + `zeno 0.3.3`)
  - `fontdb 0.24.0` (`MIT`, MSRV `1.71`, `default-features = false` on WASM, `features = ["std", "fs", "memmap", "fontconfig"]` on native)
  - `unicode-bidi 0.3.18` (`MIT OR Apache-2.0`) and `unicode-linebreak 0.1.5` (`Apache-2.0`)
- **Single-Dependency Shaper+Rasterizer Option (`swash` alone):** `swash 0.2.11` includes **both** an OpenType/AAT complex script shaper (`swash::shape::ShapeContext`, supporting Arabic, Hebrew, Devanagari/Indic, Thai, Khmer, Myanmar, Hangul, Latin/Greek/Cyrillic, CJK) **and** a `zeno`-backed outline scaler/stroker/rasterizer (`swash::scale::ScaleContext` + `Render::style(zeno::Style::Stroke(...))`), with **zero ICU4X dependency** and direct support for `Transform` (`\fscx`/`\fscy`/`\frz`/`\fax`/`\fay`) and `embolden` (faux bold).
  - Tradeoff vs `harfrust`: `harfrust` is a complete port of HarfBuzz 15.2.0 (highest shaping fidelity for rare Indic/SEA/Arabic/AAT edge cases, matching libass's HarfBuzz engine), whereas `swash::shape` is smaller (~150–250 KiB saved by not duplicating shaper tables) and already covers mainstream complex scripts well. Pairing `harfrust` (shaping) + `swash`/`zeno` (scaling/stroking/rasterizing, both sharing `skrifa`/`read-fonts`) gives libass-grade shaping without `cosmic-text`'s MSRV 1.89 bump or `parley`'s ICU4X bloat.
- **No `getrandom` needed:** Neither `harfrust`, `skrifa`, `swash`, `zeno`, nor `fontdb` (with `default-features = false`) requires `getrandom`/JS crypto on `wasm32`, preserving pure-MVP `pkg-compat/` compatibility (Chromium 57+ / Tizen 5 / webOS 5).

#### D. Ultra-Lightweight Stack (`ab_glyph` or `fontdue`)
- **Strengths:** Tiny WASM delta (~50–90 KiB), 1–3 dependencies, zero complex tables, `no_std`-compatible.
- **Severe Limitations for Subtitles:**
  - **No GSUB/GPOS shaping:** Arabic letters appear disconnected and unshaped; Thai/Vietnamese/Devanagari combining marks misplace or overlap; OpenType kerning (`GPOS`) in modern fonts (including Inter, Noto Sans, and many CFF/OTF fonts without a legacy `kern` table) is ignored.
  - **No BiDi reordering:** Arabic/Hebrew subtitles render backwards unless `unicode-bidi` is added manually.
  - **No stroke rasterization in `fontdue`:** `fontdue` rasterizes filled bitmaps directly and does not expose path commands for stroking `\bord` outlines or `\p1` vector drawings (forcing blurry morphological dilation approximations). `ab_glyph` uses `owned_ttf_parser` so outlines can be extracted via `ttf_parser::OutlineBuilder`, but still needs `zeno` or `tiny-skia` to stroke them.
- **Verdict:** Suitable only for a minimal Latin-only SRT/WebVTT fallback mode if WASM size must stay under ~100 KiB; unsuitable for global subtitles (Arabic, Hebrew, Thai, Indic, Vietnamese combining marks) or ASS.

### 1.3 Outline, Border, Drop-Shadow, Blur, and `\p1` Vector Drawing Rendering

How subtitle layers are constructed (matching `libass`'s architecture in [ass_render.c](https://github.com/libass/libass/blob/master/libass/ass_render.c) and [ass_bitmap.c](https://github.com/libass/libass/blob/master/libass/ass_bitmap.c)):

1. **Vector Outline Stroking (`\bord`, `\xbord`, `\ybord`) & Vector Drawings (`\p1`..`\pN`, `\clip`):**
   - **`zeno` (`0.3.3`, `Apache-2.0 OR MIT`, 0 required deps):** Already included when using `swash` (`render` feature). Supports `zeno::Mask::new(path)` with `Style::Fill(Fill::NonZero)` and `Style::Stroke(Stroke::new(2.0 * bord).join(Join::Round).cap(Cap::Round))`, arbitrary 2D `Transform` (including anisotropic `\xbord`/`\ybord` scaling by scaling path by `(1/xbord, 1/ybord)`, stroking at `2.0`, and scaling back — or scaling stroke coords), and subpixel placement. Also rasterizes `\p1` vector drawings (`m`, `l`, `b` cubic Béziers, `s` B-splines converted to cubics) into alpha masks with zero extra dependencies!
   - **`tiny-skia` (`0.12.0`, `BSD-3-Clause`):** Full 2D RGBA `Pixmap` canvas with `fill_path`, `stroke_path`, `ClipMask`, and Porter-Duff blending. Better if you want hardware-free RGBA compositing, anti-aliased vector `\clip`/`\iclip`, and opaque boxes (`BorderStyle=3`) in one API, at the cost of ~150–250 KiB WASM and a BSD-3-Clause attribution notice.
   - **Morphological Dilation / SDF fallback (pure Rust, ~0 KiB deps):** If using a bitmap-only rasterizer (`fontdue`), outlines can be approximated via a 2D Euclidean Distance Transform (Felzenszwalb & Huttenlocher $O(W \cdot H)$ separable EDT) thresholded at `radius = bord` with 1px AA feathering. Pros: fast, handles arbitrary non-uniform `\xbord`/`\ybord` cleanly without self-intersection artifacts from thin/broken font outlines. Cons: slightly softer corners than true vector stroke and cannot rasterize `\p1` drawings without a path rasterizer.
2. **Blur (`\blur` and `\be`):**
   - **`\be<N>` (Blur Edges):** Per `libass` ([ass_bitmap.c](https://github.com/libass/libass/blob/master/libass/ass_bitmap.c), [ass_parse.c](https://github.com/libass/libass/blob/master/libass/ass_parse.c)), `be` is clamped to `MAX_BE = 127` and applies `N` passes of a 3×3 binomial kernel `[[1,2,1],[2,4,2],[1,2,1]] / 16` (separable `[1,2,1]/4` horizontal + vertical). Trivially implemented in ~40 lines of zero-dep pure Rust. Note: `\be` does **not** scale with video resolution (screen pixels).
   - **`\blur<strength>` (Gaussian Blur):** Per `libass` ([ass_render.c](https://github.com/libass/libass/blob/master/libass/ass_render.c), [ass_blur.c](https://github.com/libass/libass/blob/master/libass/ass_blur.c)), `libass` scales `blur` by `blur_scale * (2.0 / sqrt(ln(256)))` (≈ `blur_scale * 0.84932`, scaling with `LayoutRes` / video height) and uses a cascade multi-scale separable Gaussian filter (2× downscale with `[1,5,10,10,5,1]/32` for large radii). In pure Rust (`libbitsub-core`), a **separable 1D Gaussian convolution** (for small σ ≤ 4px) combined with **3-pass box blur** or **2× pyramid downscale-blur-upscale** (for large σ, matching `ass_blur.c`) takes ~100–150 lines of zero-dep Rust and runs in sub-millisecond time on single-line subtitle alpha masks.
3. **Layer Compositing Order (ASS / SRT / VTT):**
   - Per `libass` ([ass_render.c](https://github.com/libass/libass/blob/master/libass/ass_render.c)): render **Shadow** (`BackColour`, offset by `(xshad, yshad)`, derived from outline mask if outline > 0 else fill mask; or from opaque box if `BorderStyle=3`), then **Border/Outline** (`OutlineColour`, or opaque box for `BorderStyle=3`), then **Primary/Secondary Fill** (`PrimaryColour` / `SecondaryColour` for karaoke). Note a subtle `libass` detail: when `PrimaryColour` is semi-transparent, `libass` subtracts the fill mask from the border mask (`bm_o = max(0, bm_o - bm_g)`) so the outline does not bleed behind translucent fill pixels!

---

## 2. Text Subtitle Formats & Rendering Semantics

### 2.1 SubRip (`.srt`)

SRT has no formal RFC/W3C standard; de-facto behavior is defined by SubRip, VLC, mpv, and FFmpeg's [libavformat/srtdec.c](https://github.com/FFmpeg/FFmpeg/blob/master/libavformat/srtdec.c) and [libavcodec/htmlsubtitles.c](https://github.com/FFmpeg/FFmpeg/blob/master/libavcodec/htmlsubtitles.c).

- **Block structure:** Optional UTF-8 BOM (`\u{FEFF}`), CRLF/LF/CR tolerant. Each cue is:
  1. Sequence index (integer; tolerant parsers ignore gaps/non-monotonic numbers or even missing index lines).
  2. Timing line: `HH:MM:SS,mmm --> HH:MM:SS,mmm` (real-world files frequently use `.` instead of `,`, 1–3 millisecond digits, optional trailing SubRip positioning coordinates `X1:.. X2:.. Y1:.. Y2:..`).
  3. One or more text lines terminated by a blank line.
- **Inline styling tags** (verified against FFmpeg `ff_htmlmarkup_to_ass` in [htmlsubtitles.c](https://github.com/FFmpeg/FFmpeg/blob/master/libavcodec/htmlsubtitles.c)):
  - Binary toggles (case-insensitive, intentionally **not** stack-based because malformed nested tags like `<b>foo <i>bar</b> baz</i>` are ubiquitous in real SRT files): `<b>`/`</b>`, `<i>`/`</i>`, `<u>`/`</u>`, `<s>`/`</s>`.
  - Stack-based `<font ...>` / `</font>` (up to ~16 deep): supports `color="..."` (hex `#RRGGBB`, `RRGGBB`, or named CSS/HTML colors), `face="..."`, and `size="..."`.
  - **ASS alignment & brace tags:** `{\an1}`..`{\an9}` (numpad positioning, most commonly `{\an8}` for top-center). Other `{\...}` tags and legacy MicroDVD `{Y:i}`/`{b}`/`{i}`/`{u}` braces are either stripped or mapped; literal `<<` (ASCII guillemets) must not be consumed as tags.
  - Unknown/malformed tags: fail-open (strip unrecognized tags or emit literal text rather than dropping dialogue).
- **Layout defaults:** Bottom-center (`\an2`), configurable margins (commonly ~5% vertical, ~5% horizontal), automatic word wrapping on whitespace when exceeding viewport width minus margins, white text with dark outline + subtle drop shadow (or optional translucent box).

### 2.2 WebVTT (`.vtt`)

Governed by the **W3C WebVTT: The Web Video Text Tracks Format** specification ([w3.org/TR/webvtt1/](https://www.w3.org/TR/webvtt1/)).

- **File structure (§4 Syntax):**
  - Must begin with `WEBVTT` (after optional UTF-8 BOM), optionally followed by space/tab and a header description, then a blank line.
  - Top-level blocks: `NOTE` comments, `STYLE` blocks (CSS `::cue` / `::cue(.class)` rules), `REGION` blocks (`id`, `width`, `lines`, `regionanchor`, `viewportanchor`, `scroll`), and **Cues**.
- **Cue timing & settings (§4.4, §6.3):**
  - Optional cue identifier line (any text not containing `-->`).
  - Timing line: `[HH:]MM:SS.mmm --> [HH:]MM:SS.mmm [settings...]` — **must use `.` (period)**, hours are optional (`MM:SS.mmm` is valid and common).
  - Cue settings (space-separated `key:value` pairs on the timing line):
    - `vertical:rl` | `vertical:lr` (vertical writing direction).
    - `line:<integer|percent>[,start|center|end]` — snap-to-lines integer (`0` = top, `-1` = bottom, default `auto`) or viewport percentage (`0%..100%`).
    - `position:<percent>[,line-left|center|line-right]` — inline axis anchor (`0%..100%`).
    - `size:<percent>` — cue box width as percentage of viewport (`0%..100%`, default `100%`).
    - `align:start|center|end|left|right` — text alignment inside the cue box (default `center`).
    - `region:<id>` — attaches cue to a named `REGION`.
- **Cue payload markup (§4.2, §6.4):**
  - Formatting spans: `<i>`, `<b>`, `<u>`, `<c.class1.class2>` (class span; W3C §5 defines default color classes `.white`, `.lime`, `.cyan`, `.red`, `.yellow`, `.magenta`, `.blue`, `.black` and background `.bg_*`!), `<v Speaker>` (voice span), `<lang bcp47>` (language span), `<ruby>...<rt>...</rt></ruby>` (ruby annotations).
  - Intra-cue timestamp tags: `<HH:MM:SS.mmm>` or `<MM:SS.mmm>` (progressive/karaoke reveal; splits cue into `:past` and `:future` segments).
  - Character references (HTML-like): `&amp;`, `&lt;`, `&gt;`, `&lrm;` (U+200E), `&rlm;` (U+200F), `&nbsp;` (U+00A0).
- **Practical scope for `libbitsub-core`:** Parse `WEBVTT` header, skip `NOTE`, parse `::cue` color/font rules from `STYLE` (subset), parse cue settings (`align`, `line`, `position`, `size`), support `<b>`/`<i>`/`<u>`/`<c.color>`/`<v>`/`<lang>` and the 6 character references, and sample `<timestamp>` cues cleanly into discrete frames (or render static if no timestamp tags exist).

### 2.3 Advanced SubStation Alpha (`.ass` / `.ssa`)

Verified directly against `libass` master source ([libass/ass.c](https://github.com/libass/libass/blob/master/libass/ass.c), [libass/ass_parse.c](https://github.com/libass/libass/blob/master/libass/ass_parse.c), [libass/ass_render.c](https://github.com/libass/libass/blob/master/libass/ass_render.c), [libass/ass_drawing.c](https://github.com/libass/libass/blob/master/libass/ass_drawing.c), [libass/ass_blur.c](https://github.com/libass/libass/blob/master/libass/ass_blur.c)).

#### `[Script Info]` Headers & Exact libass Semantics
- **`PlayResX`, `PlayResY`:** Virtual script coordinate space for positions, font sizes, margins, and drawings.
  - Per `ass.c`: if both are missing/≤0, libass defaults to **`384 × 288`**. If only `PlayResX == 1280` is given, `PlayResY` defaults to `1024`; otherwise missing `PlayResY` defaults to `max(1, PlayResX * 3 / 4)` and missing `PlayResX` defaults to `PlayResY * 4 / 3`.
- **`LayoutResX`, `LayoutResY`:** Optional storage/layout resolution used for aspect-ratio correction and blur/unscaled-border scaling ([ass_render.c](https://github.com/libass/libass/blob/master/libass/ass_render.c) `ass_layout_res`). Falls back to video storage resolution or `PlayResX × PlayResY`.
- **`ScaledBorderAndShadow`:** Boolean (`yes`/`no` or `>0`/`0`). Per `ass.c`, modern `libass` defaults this to **`yes` (1)** when omitted.
  - When `yes`: `border_scale = screen_scale` (output resolution / `PlayRes`).
  - When `no`: `border_scale = blur_scale` (output resolution / `LayoutRes`, i.e., borders/shadows are in storage pixels rather than `PlayRes` units).
- **`WrapStyle`:**
  - `0`: Smart wrapping — lines are balanced evenly, top line wider when uneven; `\n` is soft (ignored / treated as space), `\N` is hard break.
  - `1`: End-of-line word wrapping (greedy); only `\N` forces break.
  - `2`: No automatic word wrapping; both `\n` and `\N` force a hard line break.
  - `3`: Same as `0`, except bottom line is wider when uneven.

#### `[V4+ Styles]` (ASS) vs `[V4 Styles]` (SSA)
Standard ASS format order:  
`Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding`

- **Color Format (`&HAABBGGRR`):**
  - Byte order is **Alpha, Blue, Green, Red** (`&HAABBGGRR` in styles; `&HBBGGRR&` in `\c`/`\1c`..`\4c` override tags).
  - **Inverted Alpha:** `0x00` = **fully opaque** (alpha 255 in RGBA), `0xFF` = **fully transparent** (alpha 0 in RGBA)! Conversion: `rgba_a = 255 - ass_a`.
  - Default style colors in `libass/ass.c`: Primary = white opaque (`0xFFFFFF00` internal RGBA-inv), Secondary = yellow opaque, Outline = black opaque, Back/Shadow = 50% black (`alpha = 0x80`).
- **Font styling fields:**
  - `Bold`: `-1` or `1` means bold (weight 700), `0` means regular (400), values `>= 100` (e.g. `100..900`) are interpreted as explicit CSS/OpenType weights (verified in `ass_parse.c`).
  - `Italic`, `Underline`, `StrikeOut`: `-1` or `1` = on, `0` = off.
  - `ScaleX`, `ScaleY`: percentage (default `100.0`).
  - `Spacing`: extra inter-character spacing in `PlayRes` pixels (can be negative).
  - `Angle`: Z-axis rotation in degrees (counter-clockwise).
- **`BorderStyle`:**
  - `1`: Standard outline (`Outline` thickness in `OutlineColour`) + drop shadow (`Shadow` offset in `BackColour`).
  - `3`: Opaque background box around the line(s) padded by `Outline` (in `OutlineColour`) + optional shadow (`BackColour`).
  - `4`: `libass` extension — background box behind the whole event without per-glyph shadow.
- **`Alignment`:**
  - ASS (`[V4+ Styles]`): numpad layout `1`–`9` (`1`=bottom-left, `2`=bottom-center, `3`=bottom-right, `4`=mid-left, `5`=mid-center, `6`=mid-right, `7`=top-left, `8`=top-center, `9`=top-right).
  - Legacy SSA (`[V4 Styles]`): `1,2,3` bottom, `5,6,7` top, `9,10,11` middle (`numpad2align` in `ass.c`).
- **`[Events]`:** `Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text`. Timestamps use `H:MM:SS.cc` (centiseconds). Lower `Layer` renders underneath higher `Layer`; `MarginL/R/V` of `0` inherits the style's margin.
- **`[Fonts]` (Optional Embedded Fonts):** Legacy SSA/ASS scripts can embed UUencoded fonts inside `[Fonts]`; in MKV containers, fonts are instead stored as `Attachments` (`.ttf`/`.otf`/`.ttc`).

#### ASS Override Tags: Full Inventory vs Practical Tiering for Pure-Rust `libbitsub-core`

All 54 override tags in `libass/ass_parse.c` grouped by implementation priority for a pure-Rust static/sampled renderer:

| Tier | Tags | Semantics & Implementation Notes |
| --- | --- | --- |
| **Tier 1 — Core (Must-have for ~90%+ of dialogue & styled ASS)** | `\an<1..9>`, `\a<ssa>`, `\pos(x,y)`, `\fn<name>`, `\fs<size>`, `\b<0\|1\|100..900>`, `\i<0\|1>`, `\u<0\|1>`, `\s<0\|1>`, `\c`/`\1c`..`\4c`, `\alpha`/`\1a`..`\4a`, `\bord`, `\xbord`, `\ybord`, `\shad`, `\xshad`, `\yshad`, `\q<0..3>`, `\r[style]`, `\N`, `\n`, `\h` (U+00A0 NBSP) | Directly drives typography, colors/alphas, alignment/absolute placement, outlines, shadows, line breaks, and style resets. Easy and fast to implement cleanly in pure Rust. |
| **Tier 2 — Rich Typesetting (Common in anime/fansubs)** | `\blur<r>`, `\be<n>`, `\fscx<%>`, `\fscy<%>`, `\fsp<px>`, `\frz`/`\fr<deg>`, `\org(x,y)`, `\fax`, `\fay`, `\clip(x1,y1,x2,y2)`, `\iclip(x1,y1,x2,y2)`, `\p<scale>`, `\pbo<y>` | Pure-Rust separable/cascade blur & 3×3 `\be`; 2D affine transforms via `zeno::Transform` (note: `\org` sets rotation pivot); rectangular clip is trivial during compositing; `\p<scale>` scales coordinates by `1 / 2^(scale - 1)` ([ass_drawing.c](https://github.com/libass/libass/blob/master/libass/ass_drawing.c)) with commands `m` (move), `n` (move no-close), `l` (line), `b` (cubic Bézier), `s` (cubic B-spline), `p` (extend spline), `c` (close spline) rasterized via `zeno`. |
| **Tier 3 — Time-Varying / Animated (Requires Frame Sampling)** | `\fad(t1,t2)`, `\fade(a1,a2,a3,t1,t2,t3,t4)`, `\move(x1,y1,x2,y2[,t1,t2])`, `\t([t1,t2,][accel,]tags)`, `\k`, `\kf`/`\K`, `\ko`, `\kt` | Requires evaluating event state at timestamp $t$ relative to `event.start`. See §2.4 below. |
| **Tier 4 — Edge/Full libass Parity (Defer or Approximate)** | Vector `\clip([scale,]drawing)` / `\iclip(...)`, 3D perspective `\frx`, `\fry`, `\fe` (legacy Windows codepage), `Effect` field (`Banner`, `Scroll up`, `Scroll down`), collision avoidance stacking for overlapping non-`\pos` dialogue | Vector clip needs mask-intersection via `zeno`; `\frx`/`\fry` require 3D homography projection of glyph outline vertices before rasterization; collision detection is straightforward vertical box stacking per layer. |

### 2.4 Discrete Frame Sampling vs Animated ASS Effects

`libbitsub`'s existing bitmap subtitle API (`PgsParser`, `VobSubParser`, `DvbParser`) is **cue-index based**:
- `getTimestamps()` returns a discrete sorted array of cue start/clear timestamps.
- `findIndexAtTimestamp(time_ms)` binary-searches the active cue.
- `renderAtIndex(index)` returns a single `RenderResult` bitmap for that cue.

This maps **1:1** to static SRT, static WebVTT, and static ASS events (including overlapping simultaneous ASS cues merged into "event intervals" split at every event start/end boundary — a standard interval-partitioning sweep line).

However, **animated ASS tags** (`\fad`, `\fade`, `\move`, `\t`, `\k`/`\kf`/`\ko`, `Scroll`/`Banner`) and **WebVTT timestamp tags** (`<MM:SS.mmm>`) vary continuously across a cue's duration:

1. **Discrete Step Events (`\k`, `\ko`, WebVTT `<timestamp>`):** Have exact finite transition timestamps — splitting the timeline at each syllable/timestamp boundary yields exact zero-overhead discrete frames with no FPS polling.
2. **Continuous Animations (`\fad`/`\fade`, `\move`, `\t`, `\kf`):** Two complementary strategies fit `libbitsub`:
   - **Recommended Primary API — Time-based rendering (`renderAtTime(time_ms)` + `isAnimatedAt(time_ms)`):** Keep `getTimestamps()` for event/interval boundaries (so static intervals render **once** and cache identically to PGS/VobSub), and flag intervals containing continuous animation tags (`\fad`, `\move`, `\t`, `\kf`). On animated intervals, the JS player loop (`requestAnimationFrame` / video frame callback) calls `renderAtTime(time_ms)` directly at playback cadence — avoiding pre-baking hundreds of frames into memory.
   - **Fallback / Discrete-Index Compatibility Mode — Configurable Sampling FPS:** If a caller only uses `getTimestamps()` + `renderAtIndex()` (or pre-renders frames), sample animated intervals at a configurable rate (e.g., `15–30 fps`, or `0` for static midpoint/start snapshot where `\fad`/`\move` evaluates at peak visibility).
   - **Fast-path optimization for `\fad` / `\fade` / `\move`:** Note that `\fad`/`\fade` only changes global opacity and `\move` only changes `(x, y)` translation! Rasterizing the cue once and updating only composition `(x, y)` or alpha-scaling the RGBA buffer (or returning an opacity/offset) avoids re-shaping and re-rasterizing glyphs on every frame!

### 2.5 Existing Rust Subtitle Parser Crates vs Zero-Dep Parsers in `libbitsub-core`

Evaluated directly against crates.io metadata and upstream source code:

| Crate | Version | License | Direct Deps | Formats | Assessment for `libbitsub-core` |
| --- | --- | --- | --- | --- | --- |
| `subparse` | `0.7.0` (2021-04) | **`MPL-2.0`** | 6 (`chardet`, `combine`, `encoding_rs`, `failure`, `itertools`, `vobsub`) | SRT, SSA/ASS, IDX/SUB, VobSub | **Reject:** Copyleft `MPL-2.0` license incompatible with MIT-only simplicity; unmaintained since 2021; pulls deprecated `failure` and redundant `vobsub`. |
| `rsubs-lib` | `0.4.0` (2026-10) | `MIT` | 3 (`regex`, `serde`, `time`) | SRT, SSA/ASS, VTT | **Reject for WASM core:** Pulls `regex` (+200–400 KiB WASM alone!), `serde`, and `time`. Inspecting [src/ssa.rs](https://github.com/adracea/rsubs-lib/blob/master/src/ssa.rs) and [src/srt.rs](https://github.com/adracea/rsubs-lib/blob/master/src/srt.rs) shows it stores dialogue `text` as raw unparsed `String` (does **not** parse ASS override tags, SRT HTML tags, or WebVTT cue text spans). |
| `ass-parser` | `0.2.3` (2025-04) | `MIT OR Apache-2.0` | 2 (`hex_color`, `rand`) | ASS | **Reject:** Designed for file authoring/editing, pulls `rand` (WASM friction), uses filesystem helpers (`save_file`), and lacks an ASS override-tag parser/renderer AST. |
| `srtlib` | `0.2.0` (2024-08) | `MIT OR Apache-2.0` | 1 (`encoding_rs`) | SRT | **Reject:** Thin wrapper around SRT cue blocks; no inline HTML/`{\an}` tag parsing. |
| `srtparse` | `0.3.0` (2026-01) | `MIT` | 0 | SRT | Clean zero-dep SRT cue parser, but does not parse inline HTML/`{\an}` tags, WebVTT, or ASS. |
| `vtt` | `1.0.0` (2024-12) | `MIT OR Apache-2.0` | 1 (`serde`) | WebVTT | Basic cue parser pulling `serde`; no full cue-text/CSS span AST. |

**Recommendation:** Write clean, **zero-dependency** SRT, WebVTT, and ASS/SSA parsers directly in `libbitsub-core` (matching `libbitsub-core`'s existing zero-bloat philosophy for PGS/VobSub/DVB).
- SRT parser + HTML/`{\an}` tokenizer: ~300–450 LOC.
- WebVTT parser + cue settings + payload span parser: ~450–650 LOC.
- ASS/SSA parser (`[Script Info]`, `[V4+ Styles]`, `[Events]`, `[Fonts]`, override tag `{...}` tokenizer & `\p` path parser): ~800–1,200 LOC.
- Total: ~1,600–2,300 LOC of pure, fuzz-testable, zero-`regex`, zero-`serde`, fail-closed Rust with exact control over malformed-input guarantees (matching [docs/COMPATIBILITY.md](./COMPATIBILITY.md)).

---

## 3. Font Provisioning on Native vs WASM

### 3.1 The WASM Sandbox Constraint

In `wasm32-unknown-unknown` (browser main thread, Web Worker, or headless JS runtime), there is **no filesystem access** and no direct OS font enumeration API inside WASM:
- `fontdb::Database::load_system_fonts()` is a compile-time gated (`#[cfg(feature = "fs")]`) no-op on `wasm32`.
- All font libraries (`skrifa`, `swash`, `harfrust`, `fontdb`, `ab_glyph`, `fontdue`) expect raw uncompressed SFNT bytes (**`.ttf`**, **`.otf`**, or **`.ttc`** font collections) — **not** `.woff2` (which would require adding a Brotli + WOFF2 decoder).
- Therefore, the core API in `libbitsub-core` **must be byte-driven** (`add_font(&mut self, data: &[u8])` / `add_font_with_name(&mut self, name: &str, data: &[u8])`), letting callers supply:
  1. Embedded MKV font attachments (`.ttf`/`.otf`/`.ttc` extracted from the Matroska `Attachments` element — critical for ASS fansubs!).
  2. App-hosted fonts fetched via `fetch()` and cached in IndexedDB / Cache API on the JS side.
  3. On browsers supporting the Web **Local Font Access API** (`window.queryLocalFonts()`), JS can optionally read user-permitted OS fonts as `ArrayBuffer` blobs and pass them into WASM.

### 3.2 Candidate Open-Source Fallback Fonts (Verified Sizes & Licenses)

Exact file sizes measured from official font releases / installed upstream TTFs and licenses verified from upstream `LICENSE`/`OFL.txt` files:

| Font | License (Primary Source) | Verified File Size (Raw `.ttf`/`.ttc`) | Script Coverage | Suitability for Bundling in WASM |
| --- | --- | --- | --- | --- |
| **Liberation Sans** (v2.1.5) | **SIL OFL 1.1** (Reserved Font Name: `Liberation`; [LICENSE](https://github.com/liberationfonts/liberation-fonts/blob/main/LICENSE)) | Regular: **401.2 KiB** (`410,820 B`)<br>Bold: **404.9 KiB**<br>Italic: **406.2 KiB** | Latin, Greek, Cyrillic (metric-compatible with **Arial** — the #1 default font in ASS scripts!) | **Best Latin/ASS default** if bundling a single static Regular weight (and faux-bold/italic via `swash` `embolden`/`Transform::skew`). |
| **Roboto** (v3+ in `google/fonts/ofl/roboto`) | **SIL OFL 1.1** ([OFL.txt](https://github.com/google/fonts/blob/main/ofl/roboto/OFL.txt)); note legacy `roboto-2` was **Apache-2.0** ([LICENSE](https://github.com/googlefonts/roboto-2/blob/main/LICENSE)) | Variable `[wdth,wght]`: **477.1 KiB** (`488,584 B`)<br>Italic var: **518.5 KiB** | Latin, Greek, Cyrillic | **Strong variable-weight option:** 1 file gives true Regular + Bold (`wght` 400–700) via `skrifa`/`swash` variations (~477 KiB raw, ~220 KiB brotli). |
| **Noto Sans** (Latin/Greek/Cyrillic) | **SIL OFL 1.1** ([OFL.txt](https://github.com/notofonts/latin-greek-cyrillic/blob/main/OFL.txt)) | Static Regular: **607.0 KiB** (`621,572 B`)<br>Variable `[wdth,wght]`: **2,001.1 KiB** | Broad Latin (incl. Vietnamese), Greek, Cyrillic | Good external/CDN fallback; variable TTF is too large to embed in WASM. |
| **Inter** (v4.1) | **SIL OFL 1.1** ([LICENSE.txt](https://github.com/rsms/inter/blob/master/LICENSE.txt)) | Variable `[opsz,wght]`: **856.0 KiB** (`876,576 B`) | Latin, Greek, Cyrillic | Larger than Liberation Sans/Roboto; great UI font, heavier for WASM bundling. |
| **DejaVu Sans** (v2.37) | **Bitstream Vera + Public Domain** ([LICENSE](https://github.com/dejavu-fonts/dejavu-fonts/blob/master/LICENSE)) | ~740 KiB (full) | Broad Latin, Greek, Cyrillic, Hebrew, Arabic, symbols | Very broad glyph coverage, but heavier than Liberation Sans and less clean Arabic than Noto. |
| **Noto Sans Thai** | **SIL OFL 1.1** | Static Regular: **36.9 KiB** (`37,780 B`) | Thai | Very compact on-demand download (~37 KiB). |
| **Noto Sans Arabic** | **SIL OFL 1.1** | Static Regular: **229.4 KiB** (`234,892 B`) | Arabic | Practical on-demand CDN fetch. |
| **Noto Sans CJK** | **SIL OFL 1.1** | Regular `.ttc`: **19,028.1 KiB (~19.0 MiB)** | CJK Unified Ideographs (JP/SC/TC/KR) | **Never bundle in WASM.** Must be supplied by caller / fetched on demand (or per-language subset). |

**Licensing Note (SIL OFL 1.1 vs MIT):**
- Under **SIL OFL 1.1** ([scripts.sil.org/OFL](https://scripts.sil.org/OFL)), fonts **may** be bundled/embedded inside MIT-licensed software or WASM binaries provided: (1) the font itself is not sold *by itself*, (2) the copyright notice and SIL OFL 1.1 license text are included with redistributions, and (3) if the font is modified (e.g., **subsetted** with `fonttools`/`pyftsubset` to shrink it to ~60–120 KiB), it must **not** use any Reserved Font Name (e.g., rename a subset of Liberation Sans, whereas Noto Sans and Inter have no Reserved Font Name restriction on subsetting if OFL terms are kept).
- Legacy **Roboto v2** (`googlefonts/roboto-2`) is **Apache-2.0**, which avoids OFL Reserved Font Name rules altogether if subsetting is desired.

### 3.3 Recommended Provisioning Strategy

1. **Core API (always available on Native & WASM): Caller-Supplied Font Bytes**
   - `TextRenderer::add_font(bytes: &[u8])` loads raw `.ttf`/`.otf`/`.ttc` bytes into an in-memory `fontdb::Database` (via `load_font_data`).
   - Support an ordered **fallback chain** (requested ASS `\fn` font → MKV-attached fonts → caller-registered fallback fonts → optional default font).
   - Provide **metric-compatible alias mapping** (e.g., mapping `Arial` → `Liberation Sans`, `Times New Roman` → `Liberation Serif`, `Courier New` → `Liberation Mono` — the same standard substitution table used by `fontconfig` and `libass` on Linux).
2. **Optional Bundled Font Cargo Feature (Off by Default in WASM)**
   - Do **not** embed a 400–600 KiB font unconditionally in `libbitsub`'s default WASM binary — it would double or triple the `.wasm` download size for users who only use PGS/VobSub/DVB or who already fetch fonts from a CDN or MKV attachments.
   - Instead, offer an opt-in Cargo feature (e.g., `bundled-font`, off by default) embedding either a subsetted Latin/extended sans-serif (~80–150 KiB) or `LiberationSans-Regular.ttf` / `Roboto[wdth,wght].ttf`, while documenting JS-side `fetch()` + `addFont(Uint8Array)` as the default browser pattern.
3. **Native OS Font Discovery (`#[cfg(not(target_arch = "wasm32"))]`)**
   - Gate `fontdb`'s `["std", "fs", "memmap", "fontconfig"]` features behind `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]` (or a `system-fonts` Cargo feature enabled on native targets).
   - Expose `TextRenderer::load_system_fonts()` only when `feature = "system-fonts"` is enabled, allowing native Rust CLI/server consumers of `libbitsub-core` to discover OS fonts automatically with zero impact on `wasm32-unknown-unknown` builds.

---

## 4. Recommended Architecture for `libbitsub-core`

Given `libbitsub-core`'s constraints (**MSRV 1.85**, **MIT license**, **small WASM + MVP `pkg-compat/`**, **full international subtitle support including RTL/Arabic/Thai/CJK**, and **ASS outlines/shadows/blur/drawings**):

1. **Feature-Gate Text Subtitles (`text-subtitles`, optional in `libbitsub-core`)**
   - Keep PGS/VobSub/DVB-only builds tiny and zero-overhead when `text-subtitles` is disabled.
2. **Recommended Shaping + Rasterization Stack (MSRV 1.85-safe, MIT/Apache-2.0, zero ICU4X, zero `std::fs` on WASM):**
   - **Font Database:** `fontdb = { version = "0.24", default-features = false }` (plus `features = ["std", "fs", "memmap", "fontconfig"]` gated to `not(target_arch = "wasm32")` under a `system-fonts` feature).
   - **Complex Shaping:** `harfrust = { version = "0.16", default-features = false, features = ["libm"] }` (or `std` when `std` enabled; keep `icu` **off** to use compact built-in UCD tables) + `unicode-bidi = "0.3"` + `unicode-linebreak = "0.1"`.
     - *Alternative ultra-compact complex-script option:* `swash::shape` alone (saves ~150–250 KiB WASM by omitting `harfrust`, at slightly lower parity than HarfBuzz 15.2 on rare scripts).
   - **Glyph Scaling, Stroking & Vector Drawings (`\bord`, `\p1`):** `swash = { version = "0.2.11", default-features = false, features = ["scale", "render", "libm"] }` (shares `skrifa`/`read-fonts` with `harfrust`, bundles `zeno 0.3.3` for filled + stroked outlines, 2D `Transform`, faux `embolden`, and `\p1` vector drawing rasterization).
   - **Blur (`\blur`, `\be`) & Compositing:** Pure-Rust separable Gaussian / cascade blur + 3×3 binomial `\be` filter + straight-RGBA compositor directly producing `libbitsub-core`'s existing `RenderComposition` / RGBA frame structs.
   - **Why not `cosmic-text 0.19` or `parley 0.14`?** Both exceed `libbitsub-core`'s `rust-version = "1.85"` (`1.89` and `1.96` respectively); `parley` pulls ICU4X `compiled_data` bloat; and ASS requires custom wrapping (`WrapStyle` 0/3), anisotropic scaling (`\fscx`/`\fscy`), stroking, blur, and `\p1` vector paths that bypass high-level UI layout buffers anyway.
3. **Zero-Dependency Parsers in `crates/core/src/{srt,vtt,ass}/`:**
   - Custom pure-Rust parsers for SRT, WebVTT, and ASS/SSA (no `regex`, `serde`, `time`, or `MPL-2.0` deps) producing a shared styled-layout IR (`StyledCue` / `StyledSpan`) fed into the shaping/rasterization pipeline, with `renderAtTime(ms)` support for animated ASS/VTT cues alongside cue-index caching for static intervals.
