/**
 * Type definitions for `libbitsub/encode` — modern WASM graphical subtitle encoding,
 * SRT/WebVTT/ASS text rasterization, and cross-format subtitle transcoding.
 */

import type { OpenedSubtitles, SubtitleData } from '../ts/types'

/** YCbCr color matrix selection for PGS and DVB-SUB palette encoding. */
export type ColorMatrix = 'auto' | 'bt709-limited' | 'bt601-limited' | 'bt601-full'

/** Dithering mode applied during color quantization. */
export type DitherMode = 'none' | 'floyd-steinberg'

/** Strategy for handling overlapping cues in batch encoding. */
export type TimelineMode = 'flatten-overlaps' | 'reject-overlaps'

/** Blu-ray PGS video descriptor frame rate. */
export type PgsFrameRate = 23.976 | 24 | 25 | 29.97 | 50 | 59.94 | 60

/** Pixel bit depth for DVB-SUB regions, CLUTs, and object data segments. */
export type DvbBitDepth = 2 | 4 | 8

/** Output framing format for encoded DVB-SUB Display Sets. */
export type DvbFraming = 'pes' | 'dv' | 'raw'

/** Per-block content compression for Matroska `.mks` (`S_VOBSUB`) tracks. */
export type MksCompression = 'zlib' | 'none'

/** Raw RGBA bytes or browser bitmap surface accepted for region encoding. */
export type BitmapSource = Uint8Array | Uint8ClampedArray | ImageData | HTMLCanvasElement | OffscreenCanvas

/** Positioned RGBA bitmap region input. */
export interface EncodeRgbaRegionInput {
  x: number
  y: number
  /** Required when `rgba` is a `Uint8Array` or `Uint8ClampedArray`; inferred for `ImageData` / canvas sources. */
  width?: number
  /** Required when `rgba` is a `Uint8Array` or `Uint8ClampedArray`; inferred for `ImageData` / canvas sources. */
  height?: number
  rgba: BitmapSource
}

/** Positioned pre-indexed bitmap region input with an explicit RGBA palette. */
export interface EncodeIndexedRegionInput {
  x: number
  y: number
  width: number
  height: number
  indices: Uint8Array
  /** Flat RGBA bytes (`entries * 4`, 1..=256 entries) or array of `[r, g, b, a]` tuples. */
  palette: Uint8Array | ReadonlyArray<readonly [number, number, number, number]>
}

/** A single positioned bitmap region within a cue. */
export type EncodeRegionInput = EncodeRgbaRegionInput | EncodeIndexedRegionInput

/** Optional fade-in/fade-out metadata for PGS palette-only fade updates (`palette_update_flag = 0x80`). */
export interface FadeSpec {
  fadeInMs?: number
  fadeOutMs?: number
}

/** Common timing and flags shared by all cue input shapes. */
export interface EncodeCueBase {
  /** Presentation start time in milliseconds. */
  startMs: number
  /** Presentation end time in milliseconds (must be `> startMs`). */
  endMs: number
  /** Mark cue as forced (`forced_on_flag` in PGS, `FSTA_DSP` in VobSub). */
  forced?: boolean
  /** Optional fade metadata for PGS palette-only fade updates. */
  fade?: FadeSpec
}

/** Cue defined by one or more positioned bitmap regions. */
export interface EncodeCueWithRegions extends EncodeCueBase {
  regions: readonly EncodeRegionInput[]
}

/** Cue defined directly from a decoded `libbitsub` `SubtitleData` frame. */
export interface EncodeCueWithSubtitleData extends EncodeCueBase {
  subtitleData: SubtitleData
}

/** Cue defined directly from a single `ImageData`, `HTMLCanvasElement`, or `OffscreenCanvas`. */
export interface EncodeCueWithBitmap extends EncodeCueBase {
  source: ImageData | HTMLCanvasElement | OffscreenCanvas
  x?: number
  y?: number
}

/** Timed subtitle cue input accepted by all graphical subtitle encoders. */
export type EncodeCueInput = EncodeCueWithRegions | EncodeCueWithSubtitleData | EncodeCueWithBitmap

/** Progress event emitted during asynchronous encode, rasterize, and transcode calls. */
export interface EncodeProgressEvent {
  phase: 'prepare' | 'rasterize' | 'encode' | 'transcode' | 'finalize'
  completed: number
  total: number
  /** Normalized progress in `0..=1`. */
  ratio: number
}

/** Execution controls shared by one-shot async encode/transcode helpers. */
export interface EncodeExecutionOptions {
  /** Offload encoding to a dedicated Web Worker when available (falls back to main thread in Node/Bun/SSR). */
  useWorker?: boolean
  /** Optional progress callback. */
  onProgress?: (event: EncodeProgressEvent) => void
  /** Optional `AbortSignal` to cancel an in-flight operation. */
  signal?: AbortSignal
}

/** Options for Blu-ray PGS (`.sup`) encoding. */
export interface PgsEncodeOptions {
  /** Video presentation width in pixels (default `1920`). */
  screenWidth?: number
  /** Video presentation height in pixels (default `1080`). */
  screenHeight?: number
  /** Video frame rate written into PCS headers (default `23.976`). */
  frameRate?: PgsFrameRate
  /** YCbCr color matrix (default `'auto'`: BT.709 limited for height > 576, BT.601 limited otherwise). */
  colorMatrix?: ColorMatrix
  /** Quantization dithering mode (default `'none'`). */
  dither?: DitherMode
  /** Overlap handling strategy (default `'flatten-overlaps'`). */
  timelineMode?: TimelineMode
  /** Enforce strict BD-ROM compliance (<=2 non-overlapping objects/windows, 1 MiB coded buffer; default `true`). */
  strictBluray?: boolean
  /** Step rate (Hz) for palette-only fades; defaults to `frameRate`. */
  paletteFadeFps?: number
}

/** Options for VobSub (`.idx`/`.sub`) and raw `S_VOBSUB` track encoding. */
export interface VobSubEncodeOptions {
  /** Video canvas width in pixels (default `720`, max `4095`). */
  screenWidth?: number
  /** Video canvas height in pixels (default `480`, max `4095`). */
  screenHeight?: number
  /** Two-letter ISO 639-1 (or 3-letter ISO 639-2) language code (default `'en'`). */
  language?: string
  /** Subpicture stream index `0..=31` (default `0`). */
  trackIndex?: number
  /** Optional explicit 16-entry RGB palette (48 flat RGB bytes or 16 `[r, g, b]` tuples). */
  palette?: Uint8Array | ReadonlyArray<readonly [number, number, number]>
  /** Quantization dithering mode (default `'none'`). */
  dither?: DitherMode
  /** Overlap handling strategy (default `'flatten-overlaps'`). */
  timelineMode?: TimelineMode
  /** Emit DVD `CHG_COLCON` (`0x07`) overrides when a cue needs >4 colors (default `true`). */
  allowChgColcon?: boolean
  /** Pad odd cue heights to even `>= 2` for FFmpeg/DVD player compatibility (default `true`). */
  evenHeight?: boolean
  /** Maximum SPU byte size (default `65526`; use `53220` for strict DVD-Video). */
  maxSpuBytes?: number
}

/** Container-level options for Matroska `.mks` (`S_VOBSUB`) encoding. */
export interface MksEncodeOptions {
  muxingApp?: string
  writingApp?: string
  defaultCompression?: MksCompression
}

/** Track definition for single- or multi-track Matroska `.mks` encoding. */
export interface MksTrackInput {
  cues: readonly EncodeCueInput[]
  options?: VobSubEncodeOptions
  trackName?: string
  languageBcp47?: string
  isDefault?: boolean
  isForced?: boolean
  compression?: MksCompression
}

/** Options for ETSI EN 300 743 DVB-SUB encoding. */
export interface DvbEncodeOptions {
  /** Display canvas width in pixels (default `1920`, max `4096`). */
  screenWidth?: number
  /** Display canvas height in pixels (default `1080`, max `4096`). */
  screenHeight?: number
  /** Pixel bit depth (default `8`). */
  bitDepth?: DvbBitDepth
  /** Output framing (`'pes'`, `'dv'`, or `'raw'`; default `'pes'`). */
  framing?: DvbFraming
  /** Composition `page_id` (default `1`). */
  pageId?: number
  /** Emit Display Definition Segments (`undefined` = auto when dimensions != 720x576). */
  emitDds?: boolean
  /** YCbCr color matrix (default `'auto'` -> BT.601 limited). */
  colorMatrix?: ColorMatrix
  /** Quantization dithering mode (default `'none'`). */
  dither?: DitherMode
  /** Overlap handling strategy (default `'flatten-overlaps'`). */
  timelineMode?: TimelineMode
  /** Pad odd region heights to even `>= 2` (default `true`). */
  evenHeight?: boolean
}

/** Complete encoded VobSub `.idx` + `.sub` + 48-byte RGB palette output. */
export interface EncodedVobSub {
  idx: string
  sub: Uint8Array
  /** 48-byte flat RGB palette (16 entries x 3 bytes). */
  palette: Uint8Array
}

/** A single raw DVD SPU packet without MPEG-2 PS/PES framing. */
export interface RawVobSubPacket {
  startMs: number
  durationMs: number
  spu: Uint8Array
  forced: boolean
}

/** Container-ready raw `S_VOBSUB` track output. */
export interface RawVobSubTrack {
  codecPrivate: string
  /** 48-byte flat RGB palette (16 entries x 3 bytes). */
  palette: Uint8Array
  language: string
  packets: RawVobSubPacket[]
}

/** One timed DVB-SUB Display Set payload wrapped as a PES data field (`0x20 0x00 ... 0xFF`). */
export interface DvbRawCuePacket {
  ptsMs: number
  /** Full PES data field (`0x20 0x00 <segments...> 0xFF`). */
  payload: Uint8Array
  /** Raw ETSI segments starting at `0x0F` (suitable for Matroska `S_DVBSUB`). */
  segmentsOnly: Uint8Array
}

// =============================================================================
// Text & Full ASS Subtitle Types
// =============================================================================

/** Text subtitle input format (`'auto'` detects SRT, WebVTT, or ASS/SSA). */
export type TextFormat = 'auto' | 'srt' | 'vtt' | 'ass' | 'plain'

/** RGBA color tuple `[r, g, b, a]` (0..=255) or hex string (`'#RRGGBB'` / `'#RRGGBBAA'`). */
export type TextColorInput = readonly [number, number, number, number] | string

/** ASS `BorderStyle` variants. */
export type TextBorderStyle = 'outline-and-shadow' | 'opaque-box' | 'opaque-box-no-shadow'

/** Text style configuration (mirrors ASS `[V4+ Styles]` and applies to SRT/VTT/Plain cues). */
export interface TextStyleOptions {
  fontName?: string
  fontSize?: number
  primaryColor?: TextColorInput
  secondaryColor?: TextColorInput
  outlineColor?: TextColorInput
  backColor?: TextColorInput
  /** Boolean (`true` -> 700, `false` -> 400) or numeric OpenType weight (`100..=900`). */
  bold?: boolean | number
  italic?: boolean
  underline?: boolean
  strikeout?: boolean
  scaleX?: number
  scaleY?: number
  spacing?: number
  angleZ?: number
  borderStyle?: TextBorderStyle
  outlineX?: number
  outlineY?: number
  shadowX?: number
  shadowY?: number
  /** Numpad alignment `1..=9` (`2` = bottom-center). */
  alignment?: 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9
  marginL?: number
  marginR?: number
  marginV?: number
}

/** Rasterization configuration for text/SRT/WebVTT/ASS rendering. */
export interface TextRenderOptions {
  screenWidth?: number
  screenHeight?: number
  /** Sampling rate for continuous animations (`0` = static midpoint snapshot; omitted = format default). */
  animationFps?: number
  /** Keep simple `\fad(t1, t2)` cues as palette-fade hints for PGS (default `true`). */
  optimizeSimpleFade?: boolean
  /** Default style for SRT, WebVTT, plain cues, and unstyled ASS events. */
  defaultStyle?: TextStyleOptions
  /** Extra fallback font family names tried after the requested family and built-in aliases. */
  fallbackFontFamilies?: readonly string[]
}

/** Programmatic plain text cue (no markup parsing required). */
export interface PlainTextCueInput {
  startMs: number
  endMs: number
  text: string
  style?: TextStyleOptions
  forced?: boolean
}

/** Single tightly cropped RGBA bitmap region produced by `TextSubtitleEngine.renderText()`. */
export interface RenderedTextRegion {
  x: number
  y: number
  width: number
  height: number
  rgba: Uint8Array
}

/** Rasterized cue returned by `TextSubtitleEngine.renderText()` / `renderPlainCues()`. */
export interface RenderedTextCue {
  startMs: number
  endMs: number
  forced: boolean
  fade?: FadeSpec
  regions: RenderedTextRegion[]
}

/** Options for one-shot `encodeTextToPgs()`. */
export interface TextToPgsOptions extends EncodeExecutionOptions {
  format?: TextFormat
  /** Raw `.ttf`, `.otf`, or `.ttc` font buffers to load before rendering. */
  fonts?: ReadonlyArray<Uint8Array | ArrayBuffer>
  render?: TextRenderOptions
  pgs?: PgsEncodeOptions
}

/** Options for one-shot `encodeTextToVobSub()`. */
export interface TextToVobSubOptions extends EncodeExecutionOptions {
  format?: TextFormat
  fonts?: ReadonlyArray<Uint8Array | ArrayBuffer>
  render?: TextRenderOptions
  vobsub?: VobSubEncodeOptions
}

/** Options for one-shot `encodeTextToMks()`. */
export interface TextToMksOptions extends EncodeExecutionOptions {
  format?: TextFormat
  fonts?: ReadonlyArray<Uint8Array | ArrayBuffer>
  render?: TextRenderOptions
  vobsub?: VobSubEncodeOptions
  mks?: MksEncodeOptions
  trackName?: string
  languageBcp47?: string
  isDefault?: boolean
  isForced?: boolean
  compression?: MksCompression
}

/** Options for one-shot `encodeTextToDvb()`. */
export interface TextToDvbOptions extends EncodeExecutionOptions {
  format?: TextFormat
  fonts?: ReadonlyArray<Uint8Array | ArrayBuffer>
  render?: TextRenderOptions
  dvb?: DvbEncodeOptions
}

// =============================================================================
// Cross-Format Transcoding Types
// =============================================================================

/** Source subtitle input for `transcodeSubtitles()`. */
export type TranscodeSource =
  | { format: 'pgs'; data: Uint8Array | ArrayBuffer }
  | { format: 'vobsub'; idxContent: string; subData: Uint8Array | ArrayBuffer }
  | { format: 'mks'; data: Uint8Array | ArrayBuffer }
  | { format: 'dvb'; data: Uint8Array | ArrayBuffer }
  | OpenedSubtitles

/** Target format for `transcodeSubtitles()`. */
export type TranscodeTarget = 'pgs' | 'vobsub' | 'mks' | 'dvb'

/** Options for `transcodeSubtitles(..., 'mks', options)`. */
export interface TranscodeToMksOptions extends VobSubEncodeOptions, MksEncodeOptions, EncodeExecutionOptions {
  trackName?: string
  languageBcp47?: string
  isDefault?: boolean
  isForced?: boolean
  compression?: MksCompression
}

/** Mapping from target format to its transcode option type. */
export interface TranscodeOptionsByTarget {
  pgs: PgsEncodeOptions & EncodeExecutionOptions
  vobsub: VobSubEncodeOptions & EncodeExecutionOptions
  mks: TranscodeToMksOptions
  dvb: DvbEncodeOptions & EncodeExecutionOptions
}

/** Mapping from target format to its transcode return value. */
export interface TranscodeResultByTarget {
  pgs: Uint8Array
  vobsub: EncodedVobSub
  mks: Uint8Array
  dvb: Uint8Array
}
