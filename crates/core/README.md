# libbitsub-core

Pure Rust parser, renderer, and encoder core for graphical subtitles:

- **Blu-ray PGS (`.sup`)**: decode + encode (incremental and batch, multi-ODS fragmentation, strict BD-ROM 2-window compliance, palette-only fades)
- **DVD VobSub (`.idx` + `.sub`) & raw `S_VOBSUB`**: decode + encode (global 16-color palette, per-cue 2-bit RLE, optional `CHG_COLCON` `0x07` multi-band overrides)
- **Matroska `.mks` (`S_VOBSUB`)**: extract + mux (single and multi-track, RFC 1950 zlib or uncompressed)
- **DVB-SUB (ETSI EN 300 743)**: decode + encode (`Pes`, `Dv`, and `Raw` framing; 2/4/8-bit CLUTs; automatic Display Definition Segment for non-PAL resolutions)
- **Text Subtitle Rasterization (`TextSubtitleEngine`)**: zero-FFI pure-Rust SRT, WebVTT, full ASS/SSA (styles, overrides, `\p` vector drawings, `\blur`/`\be`, 2D/3D transforms, `\clip`/`\iclip`, `\fad`/`\fade`, `\move`, `\t`, karaoke `\k`/`\kf`/`\ko`, collisions), and programmatic plain cues via `harfrust` + `swash`/`zeno` + `fontdb` + `unicode-bidi` + `unicode-linebreak`

## Cargo Features

Default features enable all encoders, the text rasterizer, and native OS font discovery:

```toml
[dependencies]
libbitsub-core = "1.13.3"
```

| Feature | Default | Description |
| --- | --- | --- |
| `encode` | yes | Graphical subtitle encoders (`encode::{pgs, vobsub, mks, dvb, quantize}`) and `cues_from_*` transcoders |
| `text` | yes | Pure-Rust text parsers (`srt`, `vtt`, `ass`) and `TextSubtitleEngine` rasterizer (implies `encode`; `wasm32`-compatible) |
| `system-fonts` | yes | Enables `TextSubtitleEngine::load_system_fonts()` via `fontdb` filesystem/fontconfig scanning (implies `text`; omit on `wasm32`) |

For a minimal **decode-only** build (no encoder or text shaping dependencies):

```toml
[dependencies]
libbitsub-core = { version = "1.13.3", default-features = false }
```

For `wasm32-unknown-unknown` with encoding and caller-supplied font bytes:

```toml
[dependencies]
libbitsub-core = { version = "1.13.3", default-features = false, features = ["encode", "text"] }
```

## Encoding Bitmaps

All encoders consume `EncodeCue` values containing one or more positioned `EncodeRegion`s (`PixelBuffer::Rgba` for automatic quantization, or `PixelBuffer::Indexed` for lossless pre-indexed pixels). Overlapping cues are flattened automatically under the default `TimelineMode::FlattenOverlaps` (or rejected with `TimelineMode::RejectOverlaps`).

### Blu-ray PGS (`.sup`)

```rust
use libbitsub_core::encode::{
    EncodeCue, EncodeRegion, FadeSpec, PgsEncodeOptions, PgsEncoder, PgsFrameRate, encode_pgs,
};

let rgba = vec![255u8; 200 * 40 * 4]; // opaque white 200x40 block
let mut cue = EncodeCue::new(1_000, 3_500, vec![EncodeRegion::from_rgba(860, 940, 200, 40, rgba)]);
cue.forced = false;
cue.fade = Some(FadeSpec { fade_in_ms: 250, fade_out_ms: 250 }); // emits palette-only 0x80 fade updates

let mut opts = PgsEncodeOptions::new(1920, 1080);
opts.frame_rate = PgsFrameRate::Fps23_976;

// Batch encoding
let sup_bytes: Vec<u8> = encode_pgs(&[cue.clone()], opts.clone())?;

// Or stateful / incremental streaming
let mut encoder = PgsEncoder::new(opts)?;
let chunk: Vec<u8> = encoder.encode_cue_bytes(&cue)?;
# Ok::<(), libbitsub_core::encode::EncodeError>(())
```

### VobSub (`.idx` + `.sub`) and Raw `S_VOBSUB`

```rust
use libbitsub_core::encode::{
    EncodeCue, EncodeRegion, VobSubEncodeOptions, VobSubEncoder, encode_vobsub,
    encode_vobsub_raw_track,
};

let cue = EncodeCue::new(
    1_000,
    3_000,
    vec![EncodeRegion::from_rgba(160, 400, 400, 40, vec![255u8; 400 * 40 * 4])],
);

let opts = VobSubEncodeOptions {
    screen_width: 720,
    screen_height: 480,
    language: "en".to_string(),
    allow_chg_colcon: true, // emits DVD CHG_COLCON (0x07) when a cue needs >4 colors
    ..Default::default()
};

let encoded = encode_vobsub(&[cue.clone()], opts.clone())?;
// encoded.idx: String, encoded.sub: Vec<u8>, encoded.palette: [[u8; 3]; 16]

// Stripped CodecPrivate + raw SPU packets for Matroska muxers:
let raw_track = encode_vobsub_raw_track(&[cue], opts)?;
# Ok::<(), libbitsub_core::encode::EncodeError>(())
```

### Matroska `.mks` (`S_VOBSUB`, Single & Multi-Track)

```rust
use libbitsub_core::encode::{
    EncodeCue, MksCompression, MksEncodeOptions, MksEncoder, MksTrackInput, VobSubEncodeOptions,
    encode_vobsub_mks, encode_vobsub_mks_multi,
};

# fn example(en_cues: Vec<EncodeCue>, es_cues: Vec<EncodeCue>) -> Result<(), libbitsub_core::encode::EncodeError> {
// Single-track convenience helper (zlib-compressed by default):
let single_mks = encode_vobsub_mks(&en_cues, VobSubEncodeOptions::default())?;

// Multi-track container with per-track metadata and compression:
let multi_mks = encode_vobsub_mks_multi(
    &[
        MksTrackInput {
            cues: en_cues,
            options: VobSubEncodeOptions { language: "en".into(), ..Default::default() },
            track_name: Some("English".into()),
            language_bcp47: Some("en-US".into()),
            is_default: true,
            is_forced: false,
            compression: MksCompression::Zlib,
        },
        MksTrackInput {
            cues: es_cues,
            options: VobSubEncodeOptions { language: "es".into(), ..Default::default() },
            track_name: Some("Spanish".into()),
            language_bcp47: Some("es-ES".into()),
            is_default: false,
            is_forced: false,
            compression: MksCompression::Zlib,
        },
    ],
    MksEncodeOptions::default(),
)?;
# Ok(())
# }
```

### DVB-SUB (ETSI EN 300 743)

Supports `DvbFraming::Pes` (MPEG-2 Private Stream 1 `0x000001BD`), `DvbFraming::Dv` (`libbitsub` `"DV"` framing), and `DvbFraming::Raw` (`0x20 0x00 ... 0xFF`), at `DvbBitDepth::Bits2`, `Bits4`, or `Bits8`. Display Definition Segments (`0x14`) are emitted automatically whenever `(screen_width, screen_height) != (720, 576)` (override with `emit_dds: Some(true/false)`).

```rust
use libbitsub_core::encode::{
    DvbBitDepth, DvbEncodeOptions, DvbFraming, EncodeCue, EncodeRegion, encode_dvb,
    encode_dvb_raw_packets,
};

let cue = EncodeCue::new(
    1_000,
    3_500,
    vec![EncodeRegion::from_rgba(640, 920, 640, 64, vec![255u8; 640 * 64 * 4])],
);

let opts = DvbEncodeOptions {
    screen_width: 1920,
    screen_height: 1080,
    bit_depth: DvbBitDepth::Bits8,
    framing: DvbFraming::Pes,
    ..Default::default()
};

let pes_bytes = encode_dvb(&[cue.clone()], opts.clone())?;
let raw_packets = encode_dvb_raw_packets(&[cue], opts)?;
// For Matroska S_DVBSUB blocks, call packet.segments_only().
# Ok::<(), libbitsub_core::encode::EncodeError>(())
```

## Text, SRT, WebVTT, and Full ASS Rasterization

`TextSubtitleEngine` shapes and rasterizes SRT, WebVTT, full ASS/SSA, or programmatic `PlainTextCue`s into `EncodeCue`s. On native targets with `system-fonts`, call `load_system_fonts()`; on any target (including `wasm32`), supply TTF/OTF/TTC bytes via `add_font_data(...)`. Pure ASS `\p` vector drawings render even with zero loaded fonts.

```rust
use libbitsub_core::encode::{DvbEncodeOptions, PgsEncodeOptions, VobSubEncodeOptions};
use libbitsub_core::text::{
    TextFormat, TextRenderOptions, TextSubtitleEngine, encode_text_to_dvb, encode_text_to_mks,
    encode_text_to_pgs, encode_text_to_vobsub,
};

# fn example(srt_or_ass: &str, font_bytes: Vec<u8>) -> Result<(), libbitsub_core::encode::EncodeError> {
let mut engine = TextSubtitleEngine::new();
engine.add_font_data(font_bytes);
// Or on native targets with the `system-fonts` feature:
// engine.load_system_fonts();

let render = TextRenderOptions::default();

// Pass `None` for automatic SRT / WebVTT / ASS detection, or `Some(TextFormat::Ass)`.
let sup = encode_text_to_pgs(&mut engine, srt_or_ass, None, &render, PgsEncodeOptions::new(1920, 1080))?;
let vob = encode_text_to_vobsub(&mut engine, srt_or_ass, None, &render, VobSubEncodeOptions::default())?;
let mks = encode_text_to_mks(&mut engine, srt_or_ass, None, &render, VobSubEncodeOptions::default())?;
let dvb = encode_text_to_dvb(&mut engine, srt_or_ass, None, &render, DvbEncodeOptions::default())?;
# Ok(())
# }
```

For programmatic plain-text cues without markup parsing, use `PlainTextCue` + `engine.render_plain_cues(&cues, &render_options)` (or `plain_cues_to_document`).

## Cross-Format Transcoding

Use `cues_from_pgs`, `cues_from_vobsub`, and `cues_from_dvb` to extract positioned RGBA `EncodeCue`s from any decoder and feed them directly into any encoder:

```rust
use libbitsub_core::encode::{PgsEncodeOptions, cues_from_vobsub, encode_pgs};
use libbitsub_core::vobsub::VobSubParser;

# fn example(mks_bytes: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
let mut parser = VobSubParser::new();
parser.load_from_mks(mks_bytes)?;
let (width, height, cues) = cues_from_vobsub(&mut parser);

let sup = encode_pgs(&cues, PgsEncodeOptions::new(width, height))?;
Ok(sup)
# }
```
