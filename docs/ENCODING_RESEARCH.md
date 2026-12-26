# Graphical Subtitle Encoding Research & Specification Reference

Primary-source binary specifications, container conventions, player/tooling
compatibility rules, quantization strategy, and `libbitsub` round-trip
invariants for encoding:

1. **Blu-ray PGS** (`.sup` / HDMV Presentation Graphic Stream)
2. **VobSub** (`.idx` + `.sub`) and **Matroska `.mks`** (`S_VOBSUB`)
3. **DVB-SUB** (ETSI EN 300 743)

Every wire format, limit, and player behavior below was verified directly
against primary standards and reference implementations:

- **Standards**: ETSI EN 300 743 V1.6.1 (2018-10), IETF RFC 9559 (Matroska),
  IETF CELLAR Matroska Codec Specifications (`cellar-codec/subtitles.md`),
  ISO/IEC 13818-1 (MPEG-2 Systems).
- **FFmpeg** (`master`): `libavcodec/pgssubdec.c`, `libavformat/supdec.c`,
  `libavformat/supenc.c`, `libavcodec/dvdsubenc.c`, `libavcodec/dvdsubdec.c`,
  `libavcodec/dvdsub.c`, `libavformat/mpeg.c`, `libavcodec/dvbsubenc.c`,
  `libavcodec/dvbsubdec.c`, `libavformat/matroskaenc.c`,
  `libavutil/colorspace.h`.
- **MKVToolNix** (`main`): `src/input/r_vobsub.cpp`, `src/output/p_vobsub.cpp`,
  `src/common/spu.cpp`, `src/input/r_hdmv_pgs.cpp`, `src/output/p_hdmv_pgs.cpp`.
- **VLC** (`master`): `modules/demux/vobsub.c`, `modules/demux/vobsub.h`,
  `modules/codec/spudec/parse.c`, `modules/codec/dvbsub.c`.
- **mpv** (`master`): `sub/sd_lavc.c`.
- **BDSup2Sub** (`mjuhasz/BDSup2Sub`) & **SUPer** (`cubicibo/SUPer`):
  `SupBDWriter.java`, `SupBD.java`, `SubDvdWriter.java`, `ColorSpaceUtils.java`,
  `Framerate.java`, `SUPer/bytestream/segments.py`, `SUPer/bytestream/verifier.py`,
  `SUPer/encoder/codecctx.py`, `SUPer/display/bdvideo.py`, `SUPer/display/palette.py`.
- **`libbitsub` decoders**: `crates/core/src/{utils.rs, pgs/, vobsub/, dvb/}`.

---

## 1. Blu-ray PGS (`.sup` / HDMV Presentation Graphic Stream)

### 1.1 `.sup` Segment Header & Display Set Order

All multi-byte integers in PGS are **big-endian**. Each segment in a `.sup` file
starts with a 13-byte header (`FFmpeg libavformat/supdec.c`, `supenc.c`,
`BDSup2Sub SupBDWriter.java`, `crates/core/src/pgs/display_set.rs:60-100`):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `magic` | `0x50 0x47` (`"PG"`) |
| `2` | 4 B | `pts` | Presentation Timestamp in **90 kHz** ticks (`u32`, wraps at ~13.25 h) |
| `6` | 4 B | `dts` | Decoding Timestamp in **90 kHz** ticks (`u32`, `<= pts`; `0` = unset in software players) |
| `10` | 1 B | `segment_type` | `0x14` PDS, `0x15` ODS, `0x16` PCS, `0x17` WDS, `0x80` END |
| `11` | 2 B | `segment_length` | Payload byte length immediately following (`0..=65535`, BD-ROM PES-safe `<= 65519`) |
| `13` | `N` B | `payload` | Segment-specific body |

> **Matroska `S_HDMV/PGS` difference**: In Matroska blocks (`mkvtoolnix/p_hdmv_pgs.cpp`,
> `FFmpeg supenc.c`, `cellar-codec/subtitles.md`), the 10-byte `PG + PTS + DTS`
> prefix is stripped; each block concatenates raw `type (1 B) + length (2 B) + payload`
> segments for a complete Display Set up through `END (0x80 0x00 0x00)`.

**Canonical Display Set segment order** (BD-ROM Part 3-1 §9.14, `SupBDWriter.java`,
`SUPer/bytestream/verifier.py`):

1. **PCS (`0x16`)** — exactly 1, always first; defines screen size, composition
   state, palette reference, and object placements.
2. **WDS (`0x17`)** — 0 or 1; mandatory on Epoch Start and Acquisition Point
   (defines 1–2 non-overlapping windows).
3. **PDS (`0x14`)** — 0..8 segments (unique `palette_id` per DS; up to 8 palettes
   per epoch).
4. **ODS (`0x15`)** — 0..N segments (bitmap objects, possibly multi-segment
   fragmented; up to 64 objects per epoch).
5. **END (`0x80`)** — exactly 1, `segment_length = 0`, always last; commits the
   Display Set to the presentation plane.

**Clear / Hide Display Set** (PGS has **no explicit cue duration** — a cue stays
visible until the next Display Set replaces or clears it, per `FFmpeg pgssubdec.c:481-489`):

- Emit a Display Set at `end_pts`:
  - `PCS`: `composition_state = 0x00` (Normal), `composition_number = prev + 1`,
    `palette_update_flag = 0x00`, `palette_id = 0`, `number_of_composition_objects = 0`.
  - `WDS`: repeating the current epoch's window definition(s) (recommended by
    BD-ROM spec and emitted by `SupBDWriter.java:295-307`; optional for software
    decoders).
  - `END`: `0x80 0x00 0x00`.

---

### 1.2 Presentation Composition Segment (PCS, `0x16`)

Layout (`crates/core/src/pgs/composition.rs:57-109`, `FFmpeg pgssubdec.c:383-458`,
`SUPer/bytestream/segments.py:130-191`):

| Offset | Size | Field | Values / Constraints |
| --- | --- | --- | --- |
| `0` | 2 B | `video_width` | Frame width (e.g. `720`, `1280`, `1920`, `3840`) |
| `2` | 2 B | `video_height` | Frame height (e.g. `480`, `576`, `720`, `1080`, `2160`) |
| `4` | 1 B | `frame_rate` | High nibble = frame rate code, low nibble = `0` (see table below) |
| `5` | 2 B | `composition_number` | Incrementing `u16` per Display Set (wraps mod 65536) |
| `7` | 1 B | `composition_state` | Top 2 bits: `0x00` Normal, `0x40` Acquisition Point, `0x80` Epoch Start (`0xC0` Epoch Continue in BD-ROM — avoid, see §5) |
| `8` | 1 B | `palette_update_flag` | `0x00` = normal, `0x80` = palette-only update (no WDS/ODS allowed; must keep identical composition objects) |
| `9` | 1 B | `palette_id` | Active palette ID (`0..=7`) |
| `10` | 1 B | `number_of_composition_objects` | `0`, `1`, or `2` (`MAX_OBJECT_REFS = 2` in BD-ROM & `FFmpeg pgssubdec.c:36`) |

**Video descriptor `frame_rate` byte** (`BDSup2Sub Framerate.java`,
`SUPer/bytestream/segments.py:140-147`, `SUPer/display/bdvideo.py:55-63`):

| Byte | High Nibble | Frame Rate | Notes |
| --- | --- | --- | --- |
| `0x10` | `1` | `23.976` (`24000/1001`) | Standard film Blu-ray default |
| `0x20` | `2` | `24.000` | True 24p |
| `0x30` | `3` | `25.000` | PAL |
| `0x40` | `4` | `29.970` (`30000/1001`) | NTSC |
| `0x50` | `5` | *Reserved* | Do not emit |
| `0x60` | `6` | `50.000` | 720p50 / 576i |
| `0x70` | `7` | `59.940` (`60000/1001`) | 720p59.94 / 480i |
| `0x80` | `8` | `60.000` | UHD-BD 60p (`SUPer` only; use `0x10` if unknown) |

**Composition Object entry** (8 bytes, or 16 bytes if cropped):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `object_id` | `0..=63` (BD-ROM `MAX_EPOCH_OBJECTS = 64`) |
| `2` | 1 B | `window_id` | `0` or `1` (must match a defined window in WDS) |
| `3` | 1 B | `object_cropped_flag` / `forced_on_flag` | Bit 7 (`0x80`): cropped; Bit 6 (`0x40`): forced subtitle (`AV_SUBTITLE_FLAG_FORCED`); bits 5..0 = `0` |
| `4` | 2 B | `x` | Horizontal screen coordinate (NOT window-relative — must lie inside window `[w.x .. w.x+w.w]` per `SUPer/verifier.py:368-371`) |
| `6` | 2 B | `y` | Vertical screen coordinate (screen-relative, inside window `[w.y .. w.y+w.h]`) |
| `8` | 8 B | `crop_x, crop_y, crop_w, crop_h` | Present **only** when bit 7 (`0x80`) is set (`4 × u16 BE`) |

> **Cropping compatibility warning**: Neither `FFmpeg pgssubdec.c:380` (`@todo TODO: Implement cropping`)
> nor `libbitsub` (`crates/core/src/pgs/parser.rs:344-417`) implements cropping!
> Encoders **MUST NOT** emit `cropped_flag = 0x80`; pre-crop bitmaps before RLE
> encoding instead.

**Composition State semantics** (`FFmpeg pgssubdec.c:405-417`, `SUPer/verifier.py:190-270`,
`crates/core/src/pgs/parser.rs:463-471`):

- **`0x80` (Epoch Start)**: Complete decoder reset. Flushes all prior objects,
  palettes, and windows. Must include WDS, PDS, and ODS for any displayed objects.
  Every standalone subtitle cue (followed by a Normal clear DS) can safely start
  a new Epoch (`0x80`).
- **`0x40` (Acquisition Point)**: Random-access refresh point inside an epoch.
  Must contain all palettes and objects needed to render from scratch (both
  FFmpeg and `libbitsub` treat `0x40` as a cache-flush / seek boundary). Windows
  cannot change mid-epoch.
- **`0x00` (Normal)**: Incremental update reusing epoch windows/palettes/objects
  (used for clear/hide frames, palette-only fades, or swapping an object within
  existing windows).

---

### 1.3 Window Definition Segment (WDS, `0x17`)

Layout (`crates/core/src/pgs/window.rs:27-48`, `SUPer/bytestream/segments.py:296-346`):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `number_of_windows` | `1` or `2` (BD-ROM hard cap: max 2 windows) |
| `1 + 9*i` | 1 B | `window_id` | `0` or `1` |
| `2 + 9*i` | 2 B | `x` | Left edge on screen (`x + w <= video_width`) |
| `4 + 9*i` | 2 B | `y` | Top edge on screen (`y + h <= video_height`) |
| `6 + 9*i` | 2 B | `width` | Window width (`> 0`) |
| `8 + 9*i` | 2 B | `height` | Window height (`> 0`) |

**BD-ROM WDS rules** (`SUPer/bytestream/verifier.py:203-214, 286-290, 368-371`):
- Maximum **2 windows** per epoch (`window_id` `0` and `1`).
- If 2 windows exist, their bounding rectangles **MUST NOT overlap** (zero
  intersection area).
- Window coordinates and dimensions are **immutable for the entire epoch**
  (changing a window requires a new `EpochStart`).
- Every Composition Object referencing `window_id` must fit wholly within that
  window (`obj.x >= win.x`, `obj.y >= win.y`, `obj.x + obj.w <= win.x + win.w`,
  `obj.y + obj.h <= win.y + win.h`).
- Note: `FFmpeg pgssubdec.c:663-674` ignores WDS completely and `libbitsub`
  parses WDS without clipping to it, but BD-ROM hardware players and verifiers
  strictly enforce all four rules above.

---

### 1.4 Palette Definition Segment (PDS, `0x14`) & Colorimetry

Layout (`crates/core/src/pgs/palette.rs:19-45`, `FFmpeg pgssubdec.c:320-370`):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `palette_id` | `0..=7` (`MAX_EPOCH_PALETTES = 8`) |
| `1` | 1 B | `palette_version` | Incrementing `u8` mod 256 on changes within an epoch |
| `2 + 5*i` | 5 B | Entry: `[entry_id, Y, Cr, Cb, A]` | **Cr precedes Cb**; `A = 0` transparent, `A = 255` opaque |

**Critical Color Matrix & Range Comparison**:

| Implementation | Matrix | Range | Source |
| --- | --- | --- | --- |
| **BD-ROM Part 3-1 / SUPer / BDSup2Sub** | **BT.709** for HD (`h > 576`), **BT.601** for SD (`h <= 576`) | **Limited (studio)**: `Y ∈ [16, 235]`, `Cb, Cr ∈ [16, 240]` | `BDSup2Sub ColorSpaceUtils.java:69-97`, `SUPer/display/palette.py:31-42`, `SUPer/verifier.py:296` |
| **FFmpeg `pgssubdec.c`** | **BT.709** if `h <= 0 \|\| h > 576`; **BT.601** if `1 <= h <= 576` | **Limited (studio)** (`YUV_TO_RGB1_CCIR_BT709` / `YUV_TO_RGB1_CCIR` + `YUV_TO_RGB2_CCIR`) | `FFmpeg libavcodec/pgssubdec.c:356-362`, `libavutil/colorspace.h:35-62` |
| **VLC & mpv** | Same as FFmpeg (both decode PGS via `libavcodec` `pgssubdec.c`) | **Limited (studio)** | `mpv sub/sd_lavc.c:89, 297-302` |
| **`libbitsub` decoder** | **BT.601** | **Full range** (`R = Y + 1.402*(Cr-128)`, etc. — no `16..235` rescaling) | `crates/core/src/utils.rs:73-84`, locked by `compatibility.rs:647` |

**Exact Limited-Range Encoding Formulas** (`FFmpeg libavutil/colorspace.h:97-137`,
`BDSup2Sub ColorSpaceUtils.java:74-96`):

- **BT.709 limited** (default for HD, `height > 576`):
  ```text
  Y  = clamp(round( 16 + ( 0.2126 * R + 0.7152 * G + 0.0722 * B) * 219 / 255), 16, 235)
  Cb = clamp(round(128 + (-0.1146 * R - 0.3854 * G + 0.5000 * B) * 224 / 255), 16, 240)
  Cr = clamp(round(128 + ( 0.5000 * R - 0.4542 * G - 0.0458 * B) * 224 / 255), 16, 240)
  ```
- **BT.601 limited** (default for SD, `height <= 576`):
  ```text
  Y  = clamp(round( 16 + ( 0.2990 * R + 0.5870 * G + 0.1140 * B) * 219 / 255), 16, 235)
  Cb = clamp(round(128 + (-0.1687 * R - 0.3313 * G + 0.5000 * B) * 224 / 255), 16, 240)
  Cr = clamp(round(128 + ( 0.5000 * R - 0.4187 * G - 0.0813 * B) * 224 / 255), 16, 240)
  ```

> **Encoding recommendation**: Emit **limited-range BT.709 (HD) / BT.601 (SD)**
> by default so output matches FFmpeg, VLC, mpv, BDSup2Sub, and hardware Blu-ray
> players. Note that under `libbitsub`'s current `utils::ycbcr_to_rgba`, studio
> white `(235,128,128)` decodes to `RGB(235,235,235)` and studio black
> `(16,128,128)` to `RGB(16,16,16)` (up to ~20 channel delta on saturated colors);
> if exact `libbitsub` round-trip fidelity is desired, either upgrade
> `libbitsub`'s decoder to studio-range BT.709/BT.601 (updating goldens per
> `docs/COMPATIBILITY.md`) or expose a `ColorSpace` encoder option.

**Transparent Index Convention**:
- BD-ROM Part 3-1 and `SUPer/verifier.py:299-301` require that palette index
  **`0xFF` (255)** remain transparent (`A = 0` or omitted from PDS — at most
  **255** opaque/semi-transparent entries `0..=254` or `1..=254`).
- Meanwhile, PGS RLE has dedicated short 2-byte/3-byte opcodes specifically for
  **palette index `0x00`** (`0x00 0xNN`, `0x00 0x4N 0xNN`).
- **Best practice**: Assign transparent background (`Y=16, Cr=128, Cb=128, A=0`)
  to **index `0x00`** for maximum RLE compression, limit visible colors to
  indices **`1..=254`** (254 visible colors), and leave **index `0xFF` omitted**
  (defaulting to transparent in all decoders). Both BD-ROM verifiers and RLE
  efficiency are satisfied simultaneously.

---

### 1.5 Object Definition Segment (ODS, `0x15`) & RLE Encoding

Layout (`crates/core/src/pgs/object.rs:25-66`, `FFmpeg pgssubdec.c:225-307`,
`SUPer/bytestream/segments.py:224-280`):

**First (or sole) ODS segment** (`sequence_flag = 0xC0` single, or `0x80` first of multi):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `object_id` | `0..=63` |
| `2` | 1 B | `object_version` | Incrementing `u8` mod 256 when object changes in same epoch |
| `3` | 1 B | `sequence_flag` | `0xC0` = first & last; `0x80` = first; `0x00` = middle; `0x40` = last |
| `4` | 3 B | `object_data_length` | `u24 BE` = **`4 + total_rle_bytes`** (includes the 4 bytes of width+height!) |
| `7` | 2 B | `object_width` | Bitmap width (`> 0`, `<= video_width`) |
| `9` | 2 B | `object_height` | Bitmap height (`> 0`, `<= video_height`) |
| `11` | `N` B | `rle_fragment` | First chunk of RLE stream |

**Continuation ODS segment** (`sequence_flag = 0x00` middle, `0x40` last):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `object_id` | Same `object_id` |
| `2` | 1 B | `object_version` | Same `object_version` |
| `3` | 1 B | `sequence_flag` | `0x00` (middle) or `0x40` (last) |
| `4` | `M` B | `rle_fragment` | Next chunk of RLE stream (no `data_length`/`width`/`height`) |

**Multi-ODS Fragmentation Thresholds**:
- Raw `.sup` 16-bit `segment_length` max is `65535` (`0xFFFF`), giving a
  theoretical max of `65524` (`65535 - 11`) RLE bytes in the first ODS and
  `65531` (`65535 - 4`) in continuations.
- **BD-ROM M2TS PES-safe max** (used by both `BDSup2Sub SupBDWriter.java:114-127`
  and `SUPer/encoder/codecctx.py:230`): an MPEG-2 PES packet (`PES_packet_length`
  max `0xFFFF = 65535`) carrying a PGS segment uses 13 bytes for PES optional
  header + PTS + DTS plus 3 bytes for segment `type + length`, leaving
  `segment_length <= 0xFFEF` (**65,519 bytes**, or total `.sup` packet `0xFFFC = 65,532`):
  - **First ODS max RLE chunk**: `0xFFEF - 11 = 0xFFE4` (**65,508 bytes**).
  - **Continuation ODS max RLE chunk**: `0xFFEF - 4 = 0xFFEB` (**65,515 bytes**).
  - *(Note: `65513` appears in some authoring tools that reserve 6 extra PES bytes;
    using `0xFFE4 = 65,508` / `0xFFEB = 65,515` is the universal BD-ROM standard.)*
- **Bug to avoid** (present in `BDSup2Sub SupBDWriter.java:253`): never set
  `sequence_flag = 0x40` on intermediate fragments when there are 3+ fragments;
  use `0x80` -> `0x00` ... -> `0x40`.
- Total coded object size across all fragments must stay below the 1 MiB coded
  object buffer (`(1 << 20) - 16 * 9 = 1,048,432` bytes per `SUPer/verifier.py:326`),
  and `object_data_length` is 24-bit (`<= 0xFF_FFFF`).

**Exact PGS RLE Code Table** (`crates/core/src/pgs/rle.rs`, `FFmpeg pgssubdec.c:175-206`,
`BDSup2Sub SupBDWriter.java:328-383`):

| Byte Sequence | Bit Pattern | Meaning | Run Range |
| --- | --- | --- | --- |
| `CC` | `CC != 0x00` | 1 literal pixel of color `CC` (`1..=255`) | `1` |
| `00 00` | `00000000 00000000` | End of line (EOL) | — |
| `00 LL` | `00000000 00LLLLLL` (`L >= 1`) | `L` pixels of color `0` | `1..=63` |
| `00 4H LL` | `00000000 01HHHHHH LLLLLLLL` | `(H << 8) \| L` pixels of color `0` | `64..=16383` (`0x3FFF`) |
| `00 8L CC` | `00000000 10LLLLLL CCCCCCCC` (`L >= 1`) | `L` pixels of color `CC` | `3..=63` (use literals for 1–2) |
| `00 CH LL CC` | `00000000 11HHHHHH LLLLLLLL CCCCCCCC` | `(H << 8) \| L` pixels of color `CC` | `64..=16383` (`0x3FFF`) |

**RLE Encoding Rules**:
1. For non-zero colors of length `1` or `2`, emit literal bytes (`CC` or `CC CC`)
   — 1–2 bytes instead of 3 bytes for `00 8L CC`.
2. **Never emit run length 0** (`00 40 00`, `00 80 CC`, `00 C0 00 CC`): FFmpeg
   interprets `run == 0` as EOL (`pgssubdec.c:193`), corrupting scanlines!
3. **Never omit trailing `0` pixels before `00 00` EOL**: Both `libbitsub`
   (`crates/core/src/pgs/rle.rs:39-41`) and `FFmpeg pgssubdec.c:193-204` do NOT
   pad short lines on `00 00`, and `SupBDWriter.java:356` explicitly warns that
   SupRip breaks on short lines. Always encode **exact `width` pixels** on every
   row followed by `00 00`.
4. Split runs exceeding `16383` (`0x3FFF`) into multiple consecutive runs.

---

### 1.6 Hardware & Player Compliance Gotchas (PGS)

- **PTS / DTS ordering**: `DTS <= PTS` always. Setting `DTS = 0` on all segments
  is accepted by `FFmpeg supdec.c:59` (`pkt->dts = dts ? dts : AV_NOPTS_VALUE`),
  VLC, mpv, MKVToolNix (`r_hdmv_pgs.cpp:69` skips DTS), `libbitsub`, and
  BDSup2Sub. For strict BD-ROM hardware compliance (`SUPer/internals.py:48-59`,
  `SUPer/verifier.py:419-488`), compute real DTS from the BD-ROM decoder model:
  - Composition pixel rate `Rc = 32,000,000` pixels/s (256 Mbit/s),
  - Object decode pixel rate `Rd = 16,000,000` pixels/s (128 Mbit/s),
  - Decoded object buffer = `4 MiB` (`4 << 20`), coded object buffer = `1 MiB`,
  - `wipe_ticks = ceil(video_w * video_h * 90000 / Rc)`,
    `window_ticks = ceil(win_w * win_h * 90000 / Rc)`,
    `decode_ticks = ceil(obj_w * obj_h * 90000 / Rd)`,
  - `DTS(PCS)` must be `> PTS(previous_epoch_end)` and `PTS(PCS) - DTS(PCS) > wipe_ticks`,
  - `DTS(seg)` must be non-decreasing across all segments in the stream, and
    `PTS(seg) - DTS(seg) < 90000` (1 second max buffer residency).
- **Object dimensions**: Strict BD-ROM decoders require `8 <= width <= video_w`
  and `8 <= height <= video_h` (`SUPer/verifier.py:309`). For interlaced video
  (480i/576i/1080i), even `y` and even `height` avoid field-combing artifacts.
  Never emit `0×0` objects (`libbitsub` and FFmpeg reject them).
- **Timestamp clamping**: `.sup` uses 32-bit 90 kHz PTS (`u32::MAX / 90 ≈ 47,721,858 ms`
  ≈ 13.25 hours). Ensure `start_pts < end_pts` and non-overlapping cues (or
  combine simultaneous cues into 2 objects in 2 non-overlapping windows).

---

## 2. VobSub (`.idx` + `.sub`) and Matroska `.mks` (`S_VOBSUB`)

### 2.1 `.sub` MPEG-2 Program Stream (PS) Sector Framing

A VobSub `.sub` file is a raw sequence of **2048-byte (`0x800`) DVD MPEG-2 PS
sectors** (`BDSup2Sub SubDvdWriter.java:36-61, 175-331`, `MKVToolNix r_vobsub.cpp:499-629`,
`VLC modules/demux/vobsub.c:640-700`, `crates/core/src/vobsub/sub_parser.rs:88-200`):

**1. MPEG-2 Pack Header (14 bytes, starts every 2048-byte sector)**:
```text
00 00 01 BA                # Pack start code
44 00 04 00 04 01          # SCR (0 or PTS-based; bit 7..6 = 01 => MPEG-2)
01 89 C3                   # Program mux rate (10.08 Mbps DVD-Video max, marker bits 11)
F8                         # reserved 5 bits (11111) | pack_stuffing_length = 0 (000)
```
(`SubDvdWriter.java:37-42`, `crates/core/src/vobsub/mks_parser.rs:36-38`).

**2. PES Packet Header — First Sector of an SPU (`stream_id = 0xBD`, Private Stream 1)**:

| Offset | Size | Bytes / Value | Notes |
| --- | --- | --- | --- |
| `0` | 4 B | `00 00 01 BD` | Private Stream 1 start code |
| `4` | 2 B | `PES_packet_length` | `u16 BE`: bytes following this field in this PES packet (max `2048 - 14 - 6 = 2028`) |
| `6` | 1 B | `0x81` (or `0x80`) | `10` MPEG-2 marker + original/copy=1 (`SubDvdWriter.java:47`) |
| `7` | 1 B | `0x80` | `PTS_DTS_flags = 10` (PTS present, no DTS) |
| `8` | 1 B | `5 + S` | `PES_header_data_length` (`5` for PTS + `S ∈ 0..=5` stuffing bytes) |
| `9` | 5 B | 33-bit 90 kHz PTS | `[(pts>>29)&0x0E \| 0x21, (pts>>22)&0xFF, ((pts>>14)&0xFE)\|1, (pts>>7)&0xFF, ((pts<<1)&0xFE)\|1]` |
| `14` | `S` B | `0xFF` × `S` | Optional PES header stuffing when sector remainder is `1..=5` bytes |
| `14+S` | 1 B | `0x20 + track_idx` | DVD Subpicture substream ID (`0x20` for track 0, up to `0x3F` for track 31) |
| `15+S` | `N` B | SPU bytes | Up to `2019` (`2048 - 14 - 15`) bytes in sector 0 |

**3. PES Packet Header — Continuation Sectors of a Multi-Sector SPU**:

| Offset | Size | Bytes / Value | Notes |
| --- | --- | --- | --- |
| `0` | 4 B | `00 00 01 BD` | Private Stream 1 |
| `4` | 2 B | `PES_packet_length` | Bytes following in this sector (max `2028`) |
| `6` | 3 B | `81 00 00` | `PTS_DTS_flags = 00`, `PES_header_data_length = 0` |
| `9` | 1 B | `0x20 + track_idx` | Same substream ID (`0x20`) |
| `10` | `M` B | SPU continuation bytes | Up to `2024` (`2048 - 14 - 10`) bytes per continuation sector |

**4. 2048-Byte Sector Padding Rule** (`SubDvdWriter.java:203-216, 315-327`):
- Let `rem = 2048 - sector_bytes_used` on the final sector of an SPU:
  - If `rem == 0`: sector is full.
  - If `1 <= rem <= 5`: absorb `rem` bytes as `0xFF` stuffing inside the PES
    header (`PES_header_data_length += rem`, `PES_packet_length += rem`),
    because a Padding Stream packet requires at least 6 bytes!
  - If `rem >= 6`: append an MPEG-2 Padding Stream packet (`00 00 01 BE` +
    `u16 BE (rem - 6)` + `(rem - 6)` bytes of `0xFF`).
- **`.idx` `filepos`**: Always the exact byte offset of the cue's first
  `00 00 01 BA` pack header (an exact multiple of `0x800` when sector-aligned).
  VLC (`vlc_vobsub.c:368-375`) and MKVToolNix (`r_vobsub.cpp:477`) compute each
  cue's byte span as `next_filepos - cur_filepos`, so cues MUST be emitted in
  strictly increasing `filepos` order with no gaps or overlaps.

---

### 2.2 DVD SubPicture Unit (SPU) Binary Packet Structure

Inside the reassembled Private Stream 1 substream payload (and stored directly,
unwrapped, inside Matroska `S_VOBSUB` blocks):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `spu_size` | `u16 BE` total SPU size in bytes (max `65535`; DVD-Video hardware cap `53220` bytes; **`libbitsub` `.mks` round-trip cap `65526`** — see §5) |
| `2` | 2 B | `dcsqt_offset` | `u16 BE` byte offset to first DCSQ (`4 <= dcsqt_offset < spu_size`) |
| `4` | `E` B | Even (top) field RLE | Scanlines `0, 2, 4, ...` (`(height + 1) / 2` rows) |
| `4 + E` | `O` B | Odd (bottom) field RLE | Scanlines `1, 3, 5, ...` (`height / 2` rows) |
| `4 + E + O` | `C` B | DCSQT | Display Control Sequence Table (`dcsqt_offset == 4 + E + O`) |

**Exact 2-Bit Interlaced RLE Nibble Encoding** (`FFmpeg libavcodec/dvdsubenc.c:44-96`,
`crates/core/src/vobsub/rle.rs:173-233`):

Each scanline is coded MSB-nibble-first (high nibble of byte first, then low
nibble) using 2-bit pixel color index `C ∈ 0..=3`:

| Nibbles | Bits | Bit Layout | Run Length `L` | Value Range |
| --- | --- | --- | --- | --- |
| 1 | 4 | `LLCC` | `1..=3` | `0x4..=0xF` |
| 2 | 8 | `00LL LLCC` | `4..=15` | `0x10..=0x3F` |
| 3 | 12 | `0000 LLLL LLCC` | `16..=63` | `0x040..=0x0FF` |
| 4 | 16 | `0000 00LL LLLL LLCC` | `64..=255` | `0x0100..=0x03FF` |
| 4 (EOL) | 16 | `0000 0000 0000 00CC` | Fill remainder of line with color `C` | `0x0000..=0x0003` |

**RLE Rules & Edge Cases**:
1. **Byte alignment per scanline**: After finishing a scanline, if an odd number
   of nibbles were emitted (`nibble_count & 1 != 0`), emit one `0x0` padding
   nibble so the next scanline begins on a byte boundary (`dvdsubenc.c:90-91`,
   `dvdsubdec.c:140`, `crates/core/src/vobsub/rle.rs:82-85`).
2. **EOL optimization**: When a run reaches the end of the line (`x + len == w`)
   and `len >= 64` (or `len > 255`), emit the 4-nibble EOL code `0x0000 | color`
   (`dvdsubenc.c:75-79`). Note `libbitsub` (`vobsub/rle.rs:125-134`) and FFmpeg
   both fill the rest of the line with `color` (not hardcoded color 0).
3. **Minimum height `>= 2` and even height**:
   - **CRITICAL**: `FFmpeg libavcodec/dvdsubdec.c:394` checks `if (w > 0 && h > 1)` —
     a 1-pixel-tall SPU (`height == 1`) is **silently dropped** by FFmpeg/mpv!
   - Furthermore, some hardware DVD players require **even `height`** (FFmpeg
     `dvdsubenc.c:352-357` provides `-even_rows_fix` which appends one transparent
     row `0x00 0x00` to the odd field when `h & 1`). Always pad odd heights by 1
     transparent bottom row (so `height >= 2` and `height % 2 == 0`).

---

### 2.3 DCSQ (Display Control Sequence Table) Commands

Each DCSQ block has the layout (`dvdsubenc.c:363-413`, `dvdsubdec.c:260-380`,
`vlc_spudec_parse.c:431-565`, `crates/core/src/vobsub/sub_parser.rs:285-397`):

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `SP_DCSQ_STM` | Execution delay after PTS in **`1024 / 90000` s** (`≈ 11.3778 ms`) ticks (`u16 BE`) |
| `2` | 2 B | `SP_NXT_DCSQ_SA` | Offset from SPU start to next DCSQ, or **offset of this DCSQ itself** if last |
| `4` | `K` B | Command bytes | Sequence of commands ending in `0xFF` (`CMD_END`) |

**DCSQ Command Reference**:

| Code | Name | Args | Layout & Semantics |
| --- | --- | --- | --- |
| `0x00` | `FSTA_DSP` | 0 B | Forced start display (replaces `0x01` for forced subtitles; `dvdsubenc.c:402`) |
| `0x01` | `STA_DSP` | 0 B | Normal start display |
| `0x02` | `STP_DSP` | 0 B | Stop display (placed in 2nd DCSQ with `STM = duration`) |
| `0x03` | `SET_COLOR` | 2 B | `[(c3 << 4) \| c2, (c1 << 4) \| c0]` — maps 2-bit pixel values `3,2,1,0` (`e2,e1,p,b`) to 4-bit `.idx` palette indices `0..=15` |
| `0x04` | `SET_CONTR` | 2 B | `[(a3 << 4) \| a2, (a1 << 4) \| a0]` — 4-bit alpha `0` (transparent) to `15` (opaque); decoded as `a * 17` (`0..=255`) |
| `0x05` | `SET_DAREA` | 6 B | 12-bit inclusive `[x1, x2, y1, y2]`: `[x1>>4, ((x1&0xF)<<4)\|(x2>>8), x2&0xFF, y1>>4, ((y1&0xF)<<4)\|(y2>>8), y2&0xFF]` where `x2 = x1 + w - 1`, `y2 = y1 + h - 1` |
| `0x06` | `SET_DSPXA` | 4 B | `u16 BE top_field_offset` (`4`), `u16 BE bottom_field_offset` (`4 + even.len()`) |
| `0x07` | `CHG_COLCON` | `2+N` B | Per-region color/contrast change (`u16 BE` byte count + PXCTLI entries). **DO NOT EMIT**: ignored by `FFmpeg dvdsubdec.c` and causes desync in `libbitsub sub_parser.rs`! |
| `0xFF` | `CMD_END` | 0 B | Terminates current DCSQ command list |

**Standard 2-DCSQ Chain (28 bytes total)**:
1. **DCSQ #1** (at `dcsq1 = 4 + even.len() + odd.len()`, length 22 bytes):
   - `STM = 0x0000`
   - `next = dcsq2 = dcsq1 + 22`
   - `0x03` (3 B) + `0x04` (3 B) + `0x05` (7 B) + `0x06` (5 B) + (`0x00` if forced else `0x01`) (1 B) + `0xFF` (1 B)
2. **DCSQ #2** (at `dcsq2`, length 6 bytes):
   - `STM = ((duration_ms as u64 * 90) / 1024).clamp(1, 0xFFFF) as u16` (note: `round` or `ceil` avoids truncation; `1` tick ≈ 11.4 ms, max `65535` ticks ≈ 745.6 s)
   - `next = dcsq2` (self-reference terminates the chain)
   - `0x02` (`STP_DSP`) + `0xFF` (`CMD_END`)

> **Timing formula quirk across players**:
> - FFmpeg (`dvdsubdec.c:280`), MKVToolNix (`spu.cpp:54`), and `libbitsub`
>   (`sub_parser.rs:312`) compute `duration_ms = (STM * 1024) / 90`.
> - VLC (`vlc_spudec_parse.c:412`) approximates `STM * 11` ms (~3.3% shorter).
> - **`libbitsub` 5000 ms sentinel quirk**: `crates/core/src/vobsub/vobsub_parser.rs:314`
>   treats `packet.duration_ms == 5000` identically to "missing duration" and
>   extends the cue to `next_start`! Note `(440 * 1024) / 90 = 5006` and
>   `(439 * 1024) / 90 = 4994`, so integer `(STM * 1024) / 90` can **never**
>   equal `5000` exactly! (Verified: `439 * 1024 / 90 = 4994`, `440 * 1024 / 90 = 5006`.)
>   So any real `STM >= 1` safely avoids the 5000 ms sentinel!

---

### 2.4 `.idx` Text Format & RGB vs. YUV Palette Verification

Exact v7 `.idx` format required by DirectVobSub, VLC (`vlc_vobsub.c:127`),
MKVToolNix (`r_vobsub.cpp:74, 121-139`), FFmpeg (`libavformat/mpeg.c:780-910`),
BDSup2Sub (`SubDvdWriter.java:345-402`), and `libbitsub` (`idx_parser.rs:68-159`):

```text
# VobSub index file, v7 (do not modify this line!)

size: 720x480
org: 0, 0
scale: 100%, 100%
alpha: 100%
smooth: OFF
fadein/out: 0, 0
align: OFF at LEFT TOP
time offset: 0
forced subs: OFF
palette: 000000, ffffff, 808080, 404040, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000
custom colors: OFF, tridx: 0000, colors: 000000, 000000, 000000, 000000
langidx: 0

id: en, index: 0
timestamp: 00:00:01:000, filepos: 000000000
timestamp: 00:00:05:500, filepos: 000000800
```

**Strict Parser Compatibility Details**:
- **Line 1 magic**: MUST start with `# VobSub index file, v7` — both VLC
  (`vlc_vobsub.c:127`) and MKVToolNix (`r_vobsub.cpp:74, 127`) reject files
  missing this line or with version `< 7`.
- **`palette:` is ALWAYS 16 RGB hex entries (`RRGGBB`)** — NEVER YUV:
  - DVD `.IFO` PGC tables store `00 Y Cr Cb`, which historically caused
    confusion, **but** VobSub `.idx` `palette:` is unanimously **RGB**:
    - **FFmpeg** (`dvdsub.c:25-32`, `dvdsubdec.c:164`): parses `RRGGBB` directly
      as 24-bit RGB into `AV_PIX_FMT_PAL8`.
    - **VLC** (`modules/demux/vobsub.h:28-64`): parses 16 `RRGGBB` hex values
      and converts them to limited-range BT.601 YUV via `vobsub_palette_argb2ayvu`.
    - **mpv** (`sub/sd_lavc.c:297-302`): consumes FFmpeg's RGB palette directly.
    - **BDSup2Sub** (`SubDvdWriter.java:377-386`): writes `palette.getRGB(i)` as
      6-digit hex `RRGGBB`.
    - **`libbitsub`** (`crates/core/src/vobsub/idx_parser.rs:94-109`): parses
      6-digit hex `RRGGBB` directly via `rgb_to_rgba`.
  - Always write **all 16 entries**, comma-space separated, 6 lowercase hex
    digits with no `#` prefix (`vlc_vobsub.h:47-55` requires `sscanf` to match
    all 16 values!).
- **`id:` line**: MUST appear before any `timestamp:` lines (`MKVToolNix r_vobsub.cpp:240`,
  `FFmpeg mpeg.c:867`, `VLC vlc_vobsub.c:553`). Use ISO 639-1 2-letter code
  (`en`, `ja`, `fr`, or `--` if unknown) and `index: 0` (matching substream
  `0x20 + index`, verified in `VLC vlc_vobsub.c:687`).
- **`timestamp:` format**: `HH:MM:SS:mmm, filepos: XXXXXXXXX` (4 colon-separated
  decimal fields with zero-padded `02:02:02:03` — `VLC vlc_vobsub.c:554` and
  `FFmpeg mpeg.c:902` parse `%02d:%02d:%02d:%03d, filepos: %llx`; `MKVToolNix r_vobsub.cpp:247`
  requires `parts[1].length() >= 13`, i.e., `HH:MM:SS:mmm,`!). Always format
  `filepos` as 9 lowercase hex digits (zero-padded, no `0x` prefix).

---

### 2.5 Matroska `.mks` (`S_VOBSUB`) Container Specification

Per **IETF RFC 9559**, **CELLAR Matroska Codec Specs** (`cellar-codec/subtitles.md`),
**MKVToolNix** (`p_vobsub.cpp`), **FFmpeg** (`libavformat/matroskaenc.c`), and
**`libbitsub`** (`crates/core/src/vobsub/mks_parser.rs`):

#### EBML VINT Rules (RFC 8794 / RFC 9559 §4.2–4.4)
- **Element IDs**: Leading zero bits determine octet width (`1..=4`); marker bit
  is **part of the ID** (not stripped). Root (`EBML`, `Segment`) and direct
  children of `Segment` MUST use 4-byte IDs.
- **Element Data Sizes**: Leading zero bits determine octet width (`1..=8`);
  marker bit (`1 << (8 - width)`) is stripped to get the value. All-1s data bits
  (`(1 << (7*width)) - 1`) denote "unknown size" — write exact known sizes so
  buffers are clean and seekable.
- **Unsigned integers (`uinteger`)**: Big-endian, minimal non-zero byte width
  (`1..=8` bytes; value `0` encoded as 1 byte `0x00` — RFC 9559 §4.4 warns
  legacy parsers mishandle 0-length elements).

#### Required Element Hierarchy & Exact EBML IDs

| Element | EBML ID | Type | Value / Rules |
| --- | --- | --- | --- |
| **`EBML`** (Header) | `0x1A45DFA3` | master | Root header |
| ↳ `EBMLVersion` | `0x4286` | uint | `1` |
| ↳ `EBMLReadVersion` | `0x42F7` | uint | `1` |
| ↳ `EBMLMaxIDLength` | `0x42F2` | uint | `4` (RFC 9559 §4.3 MUST) |
| ↳ `EBMLMaxSizeLength` | `0x42F3` | uint | `8` (RFC 9559 §4.3 `1..=8`) |
| ↳ `DocType` | `0x4282` | string | `"matroska"` (RFC 9559 §4.3 MUST) |
| ↳ `DocTypeVersion` | `0x4287` | uint | `4` (if using `LanguageBCP47`) or `2` (if v2 elements only) |
| ↳ `DocTypeReadVersion` | `0x4285` | uint | `2` (RFC 9559 §7, `matroskaenc.c:2583`) |
| **`Segment`** | `0x18538067` | master | Container body |
| ↳ **`Info`** | `0x1549A966` | master | Segment metadata |
| ↳↳ `TimestampScale` | `0x2AD7B1` | uint | `1_000_000` (`0x0F 0x42 0x40` = 1 ms ticks, RFC 9559 §5.1.2.9) |
| ↳↳ `MuxingApp` | `0x4D80` | utf-8 | Optional (e.g. `"libbitsub"`) |
| ↳↳ `WritingApp` | `0x5741` | utf-8 | Optional (e.g. `"libbitsub"`) |
| ↳↳ `Duration` | `0x4489` | float | Optional f64/f32 total duration in Segment Ticks (ms) |
| ↳ **`Tracks`** | `0x1654AE6B` | master | Track declarations |
| ↳↳ **`TrackEntry`** | `0xAE` | master | One per subtitle track |
| ↳↳↳ `TrackNumber` | `0xD7` | uint | `1, 2, ...` (non-zero; `1..=126` fits in 1-byte Block VINT) |
| ↳↳↳ `TrackUID` | `0x73C5` | uint | Non-zero unique ID (RFC 9559 §5.1.4.1.2 `minOccurs = 1`) |
| ↳↳↳ `TrackType` | `0x83` | uint | `0x11` (`17` = subtitle, RFC 9559 Table 2) |
| ↳↳↳ `FlagLacing` | `0x9C` | uint | `0` (disable lacing; `p_vobsub.cpp:44`, `mks_parser.rs:429`) |
| ↳↳↳ `CodecID` | `0x86` | string | `"S_VOBSUB"` (ASCII, no NUL terminator) |
| ↳↳↳ `CodecPrivate` | `0x63A2` | binary | Stripped v7 `.idx` header (UTF-8/ASCII, see below) |
| ↳↳↳ `Language` | `0x22B59C` | string | ISO 639-2 3-letter code (e.g. `"eng"`, `"und"`) |
| ↳↳↳ `LanguageBCP47` | `0x22B59D` | string | Optional RFC 5646 BCP-47 tag (v4 element; supersedes `Language`) |
| ↳↳↳ `Name` | `0x536E` | utf-8 | Optional human-readable track title |
| ↳↳↳ `ContentEncodings` | `0x6D80` | master | Optional (for zlib compression, see below) |
| ↳ **`Cluster`** | `0x1F43B675` | master | One or more time-bounded clusters |
| ↳↳ `Timestamp` | `0xE7` | uint | Cluster base timestamp in Segment Ticks (ms) |
| ↳↳ **`BlockGroup`** | `0xA0` | master | Preferred wrapper for subtitles (RFC 9559 & CELLAR spec) |
| ↳↳↳ `Block` | `0xA1` | binary | Track VINT + `i16 BE rel_ts` + flags (`0x00`) + SPU payload |
| ↳↳↳ `BlockDuration` | `0x9B` | uint | Explicit cue duration in ms (matches SPU `STP_DSP`) |

#### `CodecPrivate` Exact Content for `S_VOBSUB`
Per `cellar-codec/subtitles.md:94-126` and `MKVToolNix r_vobsub.cpp:193-286`:
- Strip all `#` comment lines, `langidx:`, `id:`, `alt:`, `delay:`, and
  `timestamp:` lines.
- Include at minimum `size: WxH` and `palette: ...` (all 16 `RRGGBB` entries),
  plus standard settings (`org`, `scale`, `alpha`, `smooth`, `fadein/out`,
  `align`, `time offset`, `forced subs`, `custom colors`) separated by `\n`,
  with no trailing NUL byte (`FFmpeg dvdsubenc.c:434-439`).

#### Optional Zlib Compression (`ContentEncodings`)
MKVToolNix (`p_vobsub.cpp:30`) enables zlib compression by default for `S_VOBSUB`
and `libbitsub-core` already depends on `miniz_oxide` (`crates/core/Cargo.toml:23`):
- `ContentEncodings (0x6D80)` -> `ContentEncoding (0x6240)` ->
  `ContentCompression (0x5034)` -> `ContentCompAlgo (0x4254) = 0` (zlib; default
  per RFC 9559 §5.1.4.1.31.6).
- Each Block's SPU payload is compressed **independently** as a standard RFC 1950
  zlib stream (`miniz_oxide::deflate::compress_to_vec_zlib`) so random seeking
  never depends on prior blocks (RFC 9559 §5.1.4.1.31.5 MUST).
- Uncompressed (`ContentEncodings` omitted) is equally valid and supported by
  all players (FFmpeg, VLC, mpv, MKVToolNix, `libbitsub`).

#### `BlockGroup` vs. `SimpleBlock`, Cluster Splitting, and Multi-Track `.mks`
- **Use `BlockGroup (0xA0)` + `Block (0xA1)` + `BlockDuration (0x9B)`**:
  RFC 9559 §5.1.3.5.3, `cellar-codec/subtitles.md:7-10`, `FFmpeg matroskaenc.c:2895-2901`,
  and `MKVToolNix p_vobsub.cpp:63-82` all require `BlockGroup` with `BlockDuration`
  for subtitles because `SimpleBlock (0xA3)` cannot carry a duration. Keep the
  SPU's internal `STP_DSP` duration synchronized with `BlockDuration` so both
  container-driven (mpv/MKVToolNix) and SPU-driven (`libbitsub`, FFmpeg)
  decoders agree.
- **Raw SPU payload**: Block data contains ONLY the raw SPU packet (starting at
  `spu_size` + `dcsqt_offset`), with **no** MPEG-2 PS pack header, **no** PES
  header, and **no** `0x20` substream byte.
- **Block header**: `[TrackNumber VINT] [rel_ts: i16 BE] [flags: u8]`
  - `TrackNumber`: `0x80 | track_num` for `1..=126`.
  - `rel_ts = cue_ts_ms - cluster_ts_ms` (`i16`, valid range `-32768..=32767`).
  - `flags`: `0x00` for `Block` (lacing bits `0x06` = `00`, no lacing); `0x80`
    for `SimpleBlock` (keyframe bit set, no lacing).
- **Cluster splitting**: Start a new `Cluster` whenever `cue_ts_ms - cluster_ts_ms > 32767`
  (or `< 0`, or cluster byte size exceeds e.g. 5 MiB; `matroskaenc.c:2751`).
  Emit blocks in non-decreasing timestamp order.
- **Multi-track `.mks`**: Emit multiple `TrackEntry` elements under `Tracks`
  with distinct `TrackNumber` (`1, 2, ...`), `TrackUID`, `Language`/`LanguageBCP47`,
  `Name`, and `CodecPrivate`, and interleave their `BlockGroup`s by timestamp
  inside `Cluster`s. *(Note: `libbitsub`'s `extract_vobsub_from_mks` currently
  selects only the first `S_VOBSUB` track.)*

---

## 3. DVB-SUB (ETSI EN 300 743 V1.6.1)

### 3.1 Segment Header & Display Set Order

All multi-byte integers are **big-endian**. Every subtitling segment uses a
6-byte header (ETSI EN 300 743 Clause 7.2.0.1, Table 6 & Table 7):

| Offset | Size | Field | Values |
| --- | --- | --- | --- |
| `0` | 1 B | `sync_byte` | `0x0F` |
| `1` | 1 B | `segment_type` | `0x14` DDS, `0x10` PCS, `0x11` RCS, `0x12` CDS, `0x13` ODS, `0x80` EDS (`0xFF` stuffing) |
| `2` | 2 B | `page_id` | Composition page ID (typically `0x0001`, matches `FFmpeg dvbsubenc.c:30`) |
| `4` | 2 B | `segment_length` | Payload byte length immediately following (`0..=65535`) |
| `6` | `N` B | `segment_data_field` | Segment payload |

**Canonical Display Set segment order** (ETSI EN 300 743 Clause 4.4):
1. **DDS (`0x14`)** — Display Definition Segment (mandatory for HD/UHD, omit for legacy SD)
2. **PCS (`0x10`)** — Page Composition Segment
3. **RCS (`0x11`)** — Region Composition Segment(s) *(MUST precede ODS for `libbitsub`!)*
4. **CDS (`0x12`)** — CLUT Definition Segment(s)
5. **ODS (`0x13`)** — Object Data Segment(s)
6. **EDS (`0x80`)** — End of Display Set Segment (`segment_length = 0`)

> **Ordering invariant**: `FFmpeg dvbsubenc.c:383-539` emits `DDS -> PCS -> CDS -> RCS -> ODS -> EDS`,
> which also puts `RCS` before `ODS`. ETSI Clause 4.4 canonical order
> (`DDS -> PCS -> RCS -> CDS -> ODS -> EDS`) satisfies ETSI, FFmpeg, VLC, mpv,
> AND `libbitsub` (which binds object placements during `RCS` before decoding
> `ODS` in `crates/core/src/dvb/context.rs:256-310`).

---

### 3.2 Display Definition Segment (DDS, `0x14`)

ETSI EN 300 743 Clause 7.2.1, Table 8:
- **SDTV (720×576)**: Absence of DDS implies `720×576` (V1.2.1 legacy SDTV).
  `libbitsub` defaults to `720×576` when no DDS is present (`dvb/mod.rs:14-15`).
- **HDTV (> 720×576, e.g. 1280×720, 1920×1080) and non-720×576 (e.g. 720×480)**:
  Include DDS in every Display Set (or at every acquisition/mode-change point;
  including it in every Display Set matches `FFmpeg dvbsubenc.c:352-366` and
  ensures clean random access).
- **UHDTV (3840×2160)**: Per Clause 7.2.1, UHDTV streams include DDS; without a
  display window, IRDs upscale an HD (1920×1080) canvas 2×; with `display_window_flag = 1`,
  the window size is capped at 1920×1080 inside the 3840×2160 display. Note
  `display_width` and `display_height` are **0-indexed (`dim - 1`, max `4095`)**!

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `dds_version (4) \| display_window_flag (1) \| reserved (3)` | Typically `0x00` (`version=0, window_flag=0`) |
| `1` | 2 B | `display_width` | `width - 1` (`u16 BE`, e.g. `1919` for 1920) |
| `3` | 2 B | `display_height` | `height - 1` (`u16 BE`, e.g. `1079` for 1080) |
| `5` | 8 B | `win_h_min, win_h_max, win_v_min, win_v_max` | Present **only** if `display_window_flag == 1` (`4 × u16 BE`, inclusive) |

---

### 3.3 Page Composition Segment (PCS, `0x10`)

ETSI EN 300 743 Clause 7.2.2, Tables 9–10:

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `page_time_out` | Safety expiry in seconds (`u8`, e.g. `ceil(duration_ms / 1000).clamp(1, 255)` or `30`; **never `0`** for visible cues — `libbitsub` expires `0` immediately!) |
| `1` | 1 B | `page_version (4) \| page_state (2) \| reserved (2)` | Increment `page_version` mod 16 on changes; set reserved bits to `11` (`0x03`) |
| `2 + 6*i` | 6 B | `[region_id (1), reserved 0xFF (1), x (2 BE), y (2 BE)]` | Regions **MUST** be sorted in ascending `y` (`region_vertical_address`, Clause 7.2.2) |

**`page_state` values** (Table 10):
- `0` (`00`): **Normal case** — incremental page update.
- `1` (`01`): **Acquisition point** — complete refresh of current epoch (resets
  state in `libbitsub` `dvb/context.rs:155-159`).
- `2` (`10`): **Mode change** — new page/epoch, discards all prior regions,
  CLUTs, and objects. Emitting `page_state = 2` on every self-contained cue
  (as `FFmpeg dvbsubenc.c:375` does) is the cleanest and most seek-safe pattern.
- `3` (`11`): Reserved.

**Clearing subtitles**: Emit a Display Set at `end_pts` containing:
- `DDS` (if HD/non-SD),
- `PCS` with `page_state = 2` (mode change), incremented `page_version`,
  `page_time_out = 1` (or `30`), and **0 regions**,
- `EDS` (`0x80`, length 0).

---

### 3.4 Region Composition Segment (RCS, `0x11`)

ETSI EN 300 743 Clause 7.2.3, Tables 11–15:

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `region_id` | `0..=255` |
| `1` | 1 B | `region_version (4) \| fill_flag (1) \| reserved (3)` | `fill_flag = 1` fills region with background color before drawing objects; reserved = `0x07` |
| `2` | 2 B | `region_width` | `1..=display_width` (`x + w <= display_width`) |
| `4` | 2 B | `region_height` | `1..=display_height` (`y + h <= display_height`) |
| `6` | 1 B | `compat_level (3) \| depth (3) \| reserved (2)` | `depth` & `compat_level`: `1` = 2-bit, `2` = 4-bit, `3` = 8-bit; reserved = `0x03` |
| `7` | 1 B | `CLUT_id` | Associated CLUT family ID |
| `8` | 1 B | `region_8-bit_pixel_code` | Background index when depth = 8-bit |
| `9` | 1 B | `region_4-bit (4) \| region_2-bit (2) \| reserved (2)` | Background indices when depth = 4-bit / 2-bit |
| `10 + 6*i` | 6 B | Bitmap object ref (`object_type = 0`) | `[object_id: u16 BE] [00 \| 00 \| x_hi:4] [x_lo:8] [0000 \| y_hi:4] [y_lo:8]` |

> **Depth compatibility note**: `FFmpeg dvbsubenc.c:390, 581` defaults to
> `min_bpp = 4` (4-bit / 16 colors) because some broadcast IRDs mishandle 2-bit
> regions. For 17–256 colors, use 8-bit (`depth = 3`, `compat_level = 3`).
> Objects listed in one region **MUST NOT overlap** (Clause 7.2.3).

---

### 3.5 CLUT Definition Segment (CDS, `0x12`) & Colorimetry

ETSI EN 300 743 Clause 7.2.4, Table 16:

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 1 B | `CLUT_id` | Matches `RCS.CLUT_id` |
| `1` | 1 B | `CLUT_version (4) \| reserved (4)` | Increment mod 16 when CLUT changes; reserved = `0x0F` |
| `2 + ...` | 6 B (full) or 4 B (compact) | CLUT entry | Repeating until `segment_length` |

**Per-entry header (2 bytes)**:
- Byte 0: `CLUT_entry_id` (`0..=3` for 2-bit, `0..=15` for 4-bit, `0..=255` for 8-bit).
- Byte 1: `2-bit_flag (bit 7) | 4-bit_flag (bit 6) | 8-bit_flag (bit 5) | reserved (bits 4..1, e.g. 0) | full_range_flag (bit 0)`.
  - **ETSI EN 300 743 Clause 7.2.4 MUST**: **Exactly ONE** of the 2-bit (`0x80`),
    4-bit (`0x40`), or 8-bit (`0x20`) flags shall be set per entry! (`FFmpeg dvbsubdec.c:1136-1140`
    rejects multiple flags under strict compliance.)

**Color payload**:
- **`full_range_flag = 1`** (always preferred — 4 bytes):
  `[Y (8), Cr (8), Cb (8), T (8)]` — **Cr precedes Cb**!
- **`full_range_flag = 0`** (legacy compact — 2 bytes):
  `[(Y & 0xFC) | (Cr >> 6), ((Cr << 2) & 0xC0) | ((Cb >> 2) & 0x3C) | (T >> 6)]`
  (`Y`: 6-bit, `Cr`: 4-bit, `Cb`: 4-bit, `T`: 2-bit).

**Transparency (`T`) & `Y == 0` Rule** (Clause 7.2.4, `dvbsubdec.c:1129-1130`,
`vlc_dvbsub.c:758-765`, `crates/core/src/dvb/clut.rs:163-170`):
- **`T` is INVERTED relative to alpha**: `T = 0` is fully opaque (`A = 255`);
  `T = 255 - A` (linear interpolation).
- **`Y == 0` forces 100% full transparency** regardless of `T` (Clause 7.2.4:
  "A value of zero in the `Y_value` field signals full transparency. In that
  case `Cr`, `Cb`, and `T` shall be set to zero.").
- **CRITICAL TRAP**: Opaque black (`RGBA(0, 0, 0, 255)`) **MUST NOT** encode
  `Y = 0`! Under BT.601 studio range, black naturally maps to `Y = 16, Cr = 128, Cb = 128, T = 0`
  (which is safely `>= 16 > 0`). If ever encoding full-range, clamp visible `Y >= 1`.
- For fully transparent entries (`A == 0`), write `Y = 0, Cr = 0, Cb = 0, T = 0`
  (or `Y = 0, Cr = 128, Cb = 128, T = 255` — note `Y = 0` makes all decoders
  treat it as fully transparent; `0, 0, 0, 0` is verbatim ETSI Clause 7.2.4).

**Color Matrix**: ETSI EN 300 743 Clause 7.2.4 mandates **ITU-R BT.601 studio
range** (`Y ∈ [16, 235]`, `Cb, Cr ∈ [16, 240]`) for CDS (even on HD streams;
BT.709/BT.2020/HDR uses optional V1.6.1 `ACS 0x16` alongside a BT.601 fallback
`CDS`). Both `FFmpeg dvbsubenc.c:417-420` and `FFmpeg dvbsubdec.c:1132-1133` use
BT.601 studio range (`RGB_TO_Y/U/V_CCIR` / `YUV_TO_RGB1/2_CCIR`). *(Same
`libbitsub` full-range BT.601 note as §1.4 applies.)*

---

### 3.6 Object Data Segment (ODS, `0x13`) & Exact Bit-Level RLE Tables

ETSI EN 300 743 Clause 7.2.5, Tables 17–26:

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| `0` | 2 B | `object_id` | Matches `RCS` object ref |
| `2` | 1 B | `version (4) \| coding_method (2) \| non_mod_flag (1) \| reserved (1)` | `coding_method = 0` (interlaced pixel coding); `non_mod_flag = 0` |
| `3` | 2 B | `top_field_data_block_length` | Byte length of top-field (even lines `0, 2, 4, ...`) sub-blocks |
| `5` | 2 B | `bottom_field_data_block_length` | Byte length of bottom-field (odd lines `1, 3, 5, ...`) sub-blocks (`0` = duplicate top field) |
| `7` | `T` B | Top-field `pixel-data_sub-block`s | Lines `0, 2, 4, ...` (`(h + 1) / 2` lines) |
| `7+T` | `B` B | Bottom-field `pixel-data_sub-block`s | Lines `1, 3, 5, ...` (`h / 2` lines) |
| `7+T+B` | 0 or 1 B | `8_stuff_bits` (`0x00`) | Per Table 19: include 1 `0x00` byte iff `(T + B)` is **even** so `segment_length` is always **even** |

> **Height & Field Quirk**: ETSI Clause 7.2.5.1 explicitly notes that if
> `bottom_field_data_block_length == 0`, decoders duplicate the top field onto
> the bottom field (effectively forbidding 1-line objects from being asymmetric).
> Also `FFmpeg dvbsubenc.c:515-527` encodes `h >> 1` rows in each field (dropping
> the last row on odd heights!). An encoder should encode `(h + 1) / 2` rows in
> top field and `h / 2` rows in bottom field, and **pad odd heights to even
> (`h >= 2`)** for maximum broadcast IRD & FFmpeg compatibility.

**Pixel-Data Sub-Block `data_type` Codes** (Table 21):
- `0x10`: 2-bit/pixel code string (terminated by `000000`, then `00`-padded to byte boundary)
- `0x11`: 4-bit/pixel code string (terminated by `0000 0000`, then `0000`-padded to byte boundary)
- `0x12`: 8-bit/pixel code string (terminated by `0x00 0x00`, already byte-aligned)
- `0x20` / `0x21` / `0x22`: optional 2->4 (2 B), 2->8 (4 B), 4->8 (16 B) map tables
- `0xF0`: **End of object line code** (MUST follow every scanline's code string(s); advances `y += 2` and resets `x = obj_x`)

#### Exact Bit-Level RLE Code Tables (MSB-first bit stream)

**2-Bit/Pixel Code String (`0x10`)** — ETSI Table 22 & 23, `FFmpeg dvbsubenc.c:66-123`:

| Bit Sequence | Total Bits | Meaning |
| --- | --- | --- |
| `CC` (`CC != 00`) | 2 | 1 pixel of color `CC` (`1..=3`) |
| `00 1 LLL CC` | 8 | `L + 3` (`3..=10`) pixels of color `CC` |
| `00 0 1` | 4 | 1 pixel of color `0` |
| `00 0 0 00` | 6 | **End of 2-bit code string** |
| `00 0 0 01` | 6 | 2 pixels of color `0` |
| `00 0 0 10 LLLL CC` | 12 | `L + 12` (`12..=27`) pixels of color `CC` |
| `00 0 0 11 LLLLLLLL CC` | 16 | `L + 29` (`29..=284`) pixels of color `CC` |

*(For run lengths `11` or `28`: emit `10 + 1` or `27 + 1`; pad end of string with
`00` bits to byte boundary before `0xF0`.)*

**4-Bit/Pixel Code String (`0x11`)** — ETSI Table 24 & 25, `FFmpeg dvbsubenc.c:155-204`:

| Bit Sequence | Total Bits | Meaning |
| --- | --- | --- |
| `CCCC` (`CCCC != 0000`) | 4 | 1 pixel of color `CCCC` (`1..=15`) |
| `0000 0 000` | 8 | **End of 4-bit code string** |
| `0000 0 LLL` (`L ∈ 1..=7`) | 8 | `L + 2` (`3..=9`) pixels of color `0` |
| `0000 1 0 LL CCCC` | 12 | `L + 4` (`4..=7`) pixels of color `CCCC` |
| `0000 1 1 00` | 8 | 1 pixel of color `0` |
| `0000 1 1 01` | 8 | 2 pixels of color `0` |
| `0000 1 1 10 LLLL CCCC` | 16 | `L + 9` (`9..=24`) pixels of color `CCCC` |
| `0000 1 1 11 LLLLLLLL CCCC` | 20 | `L + 25` (`25..=280`) pixels of color `CCCC` |

*(For non-zero colors of length `2`, `3`, or `8`: emit literals `2×4b`, `3×4b`,
or `7 + 1`; pad end of string with `0000` nibble if not byte-aligned before `0xF0`.)*

**8-Bit/Pixel Code String (`0x12`)** — ETSI Table 26, `FFmpeg dvbsubenc.c:227-268`:

| Byte Sequence | Bit Layout | Meaning |
| --- | --- | --- |
| `CC` (`CC != 0x00`) | `CCCCCCCC` | 1 pixel of color `CC` (`1..=255`) |
| `00 00` | `00000000 00000000` | **End of 8-bit code string** |
| `00 LL` (`L ∈ 1..=127`) | `00000000 0LLLLLLL` | `L` (`1..=127`) pixels of color `0` |
| `00 (0x80\|L) CC` (`L ∈ 3..=127`) | `00000000 1LLLLLLL CCCCCCCC` | `L` (`3..=127`) pixels of color `CC` (`L < 3` forbidden by ETSI!) |

*(For non-zero run of length 2, emit two literal bytes `CC CC`. Always emit the
end-of-string terminator before `0xF0` — even if `x == width` — see §5 `libbitsub`
invariant!)*

---

### 3.7 DVB-SUB Framing & Output Formats

| Output Format | Envelope / Structure | Notes & Max Payload |
| --- | --- | --- |
| **Raw PES data field** (ETSI Table 3) | `0x20` (`data_identifier`) + `0x00` (`subtitle_stream_id`) + `segments...` + `0xFF` (`end_of_PES_data_field_marker`) | No timestamps; inner payload of MPEG-2 PES and `"DV"` dumps |
| **MPEG-2 PES stream** (ETSI Table 2, ISO 13818-1) | `00 00 01 BD` + `u16 BE pes_len (8 + payload.len())` + `84` (`data_alignment_indicator=1`) + `80` (PTS flag) + `05` + 5-byte 33-bit 90 kHz PTS + PES data field (`20 00 ... FF`) | `pes_len <= 65535` -> max `65527` bytes payload per PES packet. Split large Display Sets across multiple PES packets sharing the **same PTS** (ETSI Clause 6.2; put `EDS` in final PES). `libbitsub` `dvb/pes.rs` requires non-zero `pes_len` and PTS present. |
| **`libbitsub` `"DV"` PTS-framed dump** (`crates/core/src/dvb/pes.rs`) | `b"DV"` (2 B) + `u32 BE pts_90k` (4 B) + `u32 BE payload_len` (4 B) + PES data field (`20 00 ... FF`) | Supports arbitrary Display Set size > 64 KiB without PES splitting; native test/dump format for `libbitsub` (`encode_dv_frame`) |
| **Matroska `S_DVBSUB`** (`cellar-codec/subtitles.md:670-699`, `FFmpeg dvbsubenc.c:277-294`) | `TrackType = 0x11`, `CodecID = "S_DVBSUB"`, **5-byte `CodecPrivate`**: `[comp_page_id: u16 BE, anc_page_id: u16 BE, subtitling_type: u8]` (`0x10` SD normal, `0x14` HD normal). `BlockGroup` + `Block` + `BlockDuration`. | Block payload = raw segments starting at `0x0F` (NO `0x20 0x00` prefix and NO `0xFF` trailing marker) |

---

## 4. Color Quantization & Alpha Handling for Subtitle Bitmaps

Subtitle bitmaps differ fundamentally from natural photographs: they consist of
**flat solid fill colors**, **crisp outlines/drop shadows**, and **1–3 px
anti-aliased alpha ramps**, and must compress tightly with **run-length
encoding (RLE)**.

### 4.1 Core Principles for Pure-Rust, WASM-Size-Friendly Quantization

1. **Zero heavy dependencies**: Keep quantization self-contained in
   `libbitsub-core` (~150–250 LoC, ~3–5 KiB WASM after `opt-level = "z"` + LTO)
   rather than pulling in large image-processing crates.
2. **Exact-palette fast path first**: Scan unique RGBA pixels (collapsing all
   `alpha == 0` pixels to canonical `[0, 0, 0, 0]`). If `unique_colors <= max_colors`,
   skip quantization entirely for lossless output.
3. **Never apply error-diffusion dithering (Floyd-Steinberg / Atkinson)** by
   default: dithering injects checkerboard noise that **explodes RLE size**
   (often 3–5× larger, risking VobSub 52–64 KiB SPU overflow and PGS coded
   buffer overflow) and creates visible shimmer on solid text strokes.
4. **Alpha-aware color distance**: Weight RGB error by alpha so near-transparent
   anti-aliasing fringes cannot pull opaque glyph colors off-hue, while
   preserving alpha accuracy (matches `FFmpeg dvdsubenc.c:98-111` premultiplied
   distance):
   ```text
   // Premultiplied 4D space for clustering & nearest-neighbor lookup:
   // p = (R * a, G * a, B * a, W_a * A), where a = A / 255.0 and W_a ≈ 1.0..1.5
   ```
   Always map `A == 0` pixels unconditionally to the reserved transparent index
   (`0`) and exclude them from clustering so they never consume a visible slot.

### 4.2 Per-Format Quantization Strategy

| Format | Palette Budget | Alpha Precision | Recommended Pure-Rust Algorithm |
| --- | --- | --- | --- |
| **PGS (`.sup`)** | **255** usable (`0` = transparent, `1..=254` visible; `255` left unset/transparent) | 8-bit (`0..=255`) | Exact fast path -> **4D Median-Cut** (or Wu's variance-minimizing quantizer) in premultiplied RGBA with 5-bit/channel (32×32×32×16) or hash histogram; optionally 2–3 iterations of weighted k-means refinement for crisp anti-aliased ramps. |
| **DVB-SUB 8-bit** | **256** (`0` = transparent, `1..=255` visible) | 8-bit (`T = 255 - A`, clamp visible `Y >= 1`) | Same as PGS, using up to 255 visible entries (`1..=255`). |
| **DVB-SUB 4-bit** | **16** (`0` = transparent, `1..=15` visible) | 8-bit (`T = 255 - A`, clamp visible `Y >= 1`) | Same 4D Median-Cut / k-means with `K = 15`. Ideal default for simple 1–2 color subtitles (much smaller ODS RLE than 8-bit). |
| **DVB-SUB 2-bit** | **4** (`0` = transparent, `1..=3` visible) | 8-bit | Same with `K = 3`; avoid as default due to hardware IRD quirks (`FFmpeg dvbsubenc.c:390`). |
| **VobSub (`.idx`/`.sub`/`.mks`)** | **Global 16 RGB** in `.idx`, **4 per cue** (`0` = transparent, `1..=3` visible) | **4-bit** (`0..=15`, quantized as `(A * 15 + 127) / 255`, expanded as `a4 * 17`) | **Two-pass global + per-cue algorithm** (see §4.3). |

### 4.3 VobSub Two-Pass Global 16-Color + Per-Cue 4-Color Strategy

Because VobSub shares a **single 16-entry RGB palette** across all cues in a
track while each SPU picks **4 entries + 4 4-bit alphas** (`SET_COLOR` + `SET_CONTR`):

1. **Pass 1 — Global 16-color RGB palette** (unless caller provides one):
   - Ignore `A == 0` pixels; collect alpha-weighted RGB histogram across **all
     cues** (weight each pixel by its alpha `A / 255.0`).
   - Run 3D Median-Cut (or k-means) to extract up to **16 representative RGB
     colors** (index `0` can hold black `000000` for transparent background).
   - If the track uses `<= 16` distinct visible RGB colors across all cues,
     store them losslessly!
2. **Pass 2 — Per-cue 4-color + 4-bit alpha selection**:
   - Slot `0`: always transparent (`color_idx = 0`, `alpha4 = 0`).
   - Bucket remaining pixels into `(global_palette_idx ∈ 0..16, alpha_bucket)`
     — either FFmpeg's 2-level alpha buckets (semi-transparent `alpha4 = 8` vs
     opaque `alpha4 = 15`, `dvdsubenc.c:130-198`) or refined **weighted mean
     4-bit alpha** per cluster (much cleaner anti-aliased outlines, where the
     same global RGB color can appear twice with `alpha4 = 15` and `alpha4 = 6`!).
   - Pick the top 3 `(global_idx, alpha4)` pairs minimizing alpha-weighted
     squared error across the cue's pixels (with optional `1..2` k-means steps
     restricted to the 16 global RGBs + continuous `alpha4 ∈ 1..=15`).
   - Map every pixel in the cue to its nearest slot `0..=3` using premultiplied
     RGBA distance.

---

## 5. `libbitsub` Round-Trip Invariants Checklist

Every item below was verified directly in `crates/core/src/` and MUST hold so
encoded outputs round-trip cleanly through `libbitsub` **and** external tools
(FFmpeg, VLC, mpv, MKVToolNix, BDSup2Sub).

### 5.1 PGS (`crates/core/src/pgs/`)

- [ ] **Header & magic**: Every segment starts with `0x50 0x47` (`"PG"`),
  followed by `u32 BE pts_90k`, `u32 BE dts_90k`, `u8 type`, `u16 BE length`
  (`display_set.rs:60-100`).
- [ ] **PCS PTS**: `DisplaySet::try_parse` overwrites `display_set.pts` when
  parsing `PCS` (`display_set.rs:133`), so `PCS` MUST carry the cue's exact
  presentation timestamp (`pts_ms * 90`).
- [ ] **Composition states**: Emit only `0x00` (Normal), `0x40` (Acquisition),
  or `0x80` (Epoch Start) — `CompositionState::try_from` (`segment.rs:46-55`)
  rejects `0xC0`.
- [ ] **No cropping**: Never set `cropped_flag = 0x80`; `PgsParser::render_at_index`
  ignores crop rects (`parser.rs:344-417`), as does FFmpeg `pgssubdec.c`.
- [ ] **ODS `data_length` exactness**: First ODS `data_length` (`u24 BE`) MUST
  equal `4 + total_rle_bytes` (`object.rs:124-142`, `parser.rs:536-565`). Any
  mismatch causes `AssembledObject::from_segments` to drop the object!
- [ ] **ODS dimensions & fragment cap**: `width > 0`, `height > 0`,
  `width * height <= 16_777_216` (`pgs/mod.rs:14`), total fragments `<= 4096`
  (`parser.rs:19`). Use `0xFFE4` (65,508 B) first / `0xFFEB` (65,515 B)
  continuation chunks.
- [ ] **Full-width RLE lines**: Every scanline MUST encode **exact `width`
  pixels** before `0x00 0x00` EOL (`rle.rs:39-41` does not advance `idx` on EOL).
  Never emit zero-length runs (`0x00 0x80 CC`, `0x00 0x40 0x00`).
- [ ] **Palette byte order**: `[entry_id, Y, Cr, Cb, A]` (`palette.rs:31-35`).
- [ ] **Object cache key**: `indexed_cache` keys on `(object_id, object_version)`
  (`parser.rs:378`); increment `object_version` if reusing an `object_id` within
  an epoch, or use `EpochStart (0x80)` per cue so cache clears automatically.
- [ ] **Clear Display Set**: Emit a trailing PCS with `composition_objects = []`
  + END at each cue's end time (`parser.rs:317-320` clears screen on empty PCS;
  otherwise `get_cue_end_time` holds until next cue or `start + 5000 ms`).
- [ ] **Color matrix caveat**: `utils::ycbcr_to_rgba` (`utils.rs:73-84`) is
  currently full-range BT.601, whereas FFmpeg/VLC/mpv/BD-ROM use studio-range
  BT.709 (HD) / BT.601 (SD). Account for this tolerance in round-trip pixel
  assertions (or update the decoder matrix with golden updates).

### 5.2 VobSub `.idx`/`.sub` & `.mks` (`crates/core/src/vobsub/`)

- [ ] **Pack header at every cue start**: Every cue in `.sub` MUST begin with
  `00 00 01 BA` (MPEG-2 pack header) followed by `00 00 01 BD` (PES Private
  Stream 1 with PTS flag `0x80` and 5-byte PTS + substream `0x20`). Required by
  `VobSubParser::load_from_sub_only` (`vobsub_parser.rs:116-127`) and
  `scan_subtitle_packet` (`sub_parser.rs:97-177`).
- [ ] **SPU field layout**: Place `top_field` at offset `4`, immediately followed
  by `bottom_field` at `4 + even.len()`, immediately followed by `DCSQT` at
  `4 + even.len() + odd.len()`. `sub_parser.rs:400-420` slices
  `even_field_range = top_offset..bottom_offset` and
  `odd_field_range = bottom_offset..dcsq_offset`!
- [ ] **Nibble order in `SET_COLOR` (`0x03`) and `SET_CONTR` (`0x04`)**:
  `[(idx3 << 4) | idx2, (idx1 << 4) | idx0]` (`sub_parser.rs:316-329`).
- [ ] **Height `>= 2` (and even)**: `width * height <= 3840 * 2160`
  (`vobsub/mod.rs:14`), `x2 >= x1`, `y2 >= y1`; `height >= 2` required by
  FFmpeg `dvdsubdec.c:394`; even height recommended for DVD players.
- [ ] **No `CHG_COLCON` (`0x07`)**: `sub_parser.rs:367` does not skip `0x07`'s
  variable payload length.
- [ ] **Stop DCSQ (`0x02`)**: Emit `STP_DSP` in the 2nd DCSQ with self-referencing
  `next_offset` (`sub_parser.rs:311-314, 383-391`). Integer `(STM * 1024) / 90`
  never equals `5000`, avoiding `vobsub_parser.rs:314`'s 5000 ms sentinel.
- [ ] **SPU max size for `.mks` round-trip**: Keep every single SPU `<= 65,526`
  bytes (`u16::MAX - 9`), because `mks_parser.rs:547-553` wraps each extracted
  SPU in a single PES packet (`pes_length = spu.len() + 9 <= 65535`). (Also
  respect the 53,220-byte DVD-Video hardware cap when targeting DVD muxers.)
- [ ] **`.mks` track & block invariants** (`mks_parser.rs`):
  - `TrackNumber >= 1`, `TrackType = 0x11`, `CodecID = "S_VOBSUB"`.
  - Non-empty `CodecPrivate` containing valid `size: WxH` and `palette: ...` lines.
  - No block lacing (`(flags & 0x06) == 0`, `mks_parser.rs:429`).
  - `Cluster.Timestamp + Block.rel_ts >= 0` (`mks_parser.rs:443`).
  - Payload length MUST equal declared `spu_size` in bytes `0..2`
    (`split_vobsub_packets`, `mks_parser.rs:607-637`).
  - Only uncompressed or zlib (`ContentCompAlgo = 0`) compression; no bzlib/lzo.
- [ ] **Debanding in round-trip tests**: `VobSubParser` enables debanding by
  default (`deband.rs:19-26`), which alters non-transparent RGB pixels on
  decode. Call `parser.set_deband_enabled(false)` when asserting exact pixel
  round-trips!

### 5.3 DVB-SUB (`crates/core/src/dvb/`)

- [ ] **Always emit `EDS` (`0x80`, length 0)** at the end of every Display Set:
  `DvbContext::apply_payload` (`context.rs:195`) publishes a cue **only** when
  `END_OF_DISPLAY_SET` is present.
- [ ] **Segment order**: Emit `RCS (0x11)` **before** `ODS (0x13)` so
  `object_placements` is populated before `apply_object` runs (`context.rs:256-310`).
  Canonical order `DDS -> PCS -> RCS -> CDS -> ODS -> EDS` satisfies both ETSI
  and `libbitsub`.
- [ ] **`DDS` (`0x14`) 0-indexed size**: Encode `width - 1` and `height - 1`
  (`segment.rs:230-231` adds `+ 1`). Omit for 720×576 or include explicitly for
  any other resolution (always include for HD).
- [ ] **`PCS` `page_time_out >= 1` for visible cues**: `page_time_out == 0`
  causes immediate expiration (`parser.rs:407-418`). Use `ceil(duration_ms / 1000).clamp(1, 255)`
  plus an explicit empty-PCS clear Display Set at `end_pts`.
- [ ] **`CLUT` rules**:
  - Exactly ONE depth flag bit (`0x80` 2-bit, `0x40` 4-bit, `0x20` 8-bit) per entry.
  - Use `full_range_flag = 1` with byte order `[Y, Cr, Cb, T]` (`T = 255 - A`).
  - **Never encode `Y == 0` for visible pixels** (`clut.rs:163-167` forces full
    transparency when `Y == 0`!).
  - Increment `CLUT_version_number` if updating a CLUT in a `Normal` page state
    (`clut.rs:118` skips unchanged versions); or use `page_state = 2` (Mode
    Change) which resets `cluts` cleanly.
- [ ] **`ODS` end-of-string terminator & `0xF0` EOL**: ALWAYS emit the
  end-of-string terminator (`000000` for 2-bit, `00000000` for 4-bit, `0x00 0x00`
  for 8-bit) and zero-pad to a byte boundary before `0xF0` on **every scanline**,
  even when `x == width` (`rle.rs:155, 238, 286` consume trailing bytes if the
  loop terminates on `x == width` without seeing end-of-string!).
- [ ] **Total region pixel budget**: Sum of `region.width * region.height`
  across all active regions MUST be `<= 16_777_216` (`dvb/mod.rs:13`,
  `context.rs:200-214`).
- [ ] **Timed framing for `DvbParser::parse`**: Raw ES without timestamps returns
  0 cues (`pes.rs:124`). Wrap Display Sets in either:
  - **`"DV"` framing** (`b"DV" + u32 BE pts_90k + u32 BE len + [0x20, 0x00, segments..., 0xFF]`), or
  - **MPEG-2 PES** (`00 00 01 BD + u16 BE pes_len + 84 80 05 + 5-byte PTS + [0x20, 0x00, segments..., 0xFF]`, `pes_len > 0` and `<= 65535`).
- [ ] **Color matrix caveat**: `dvb/clut.rs` delegates to `utils::ycbcr_to_rgba`
  (full-range BT.601), whereas ETSI EN 300 743 Clause 7.2.4 and FFmpeg use
  studio-range BT.601 (`Y ∈ [16, 235]`, `Cb/Cr ∈ [16, 240]`).
