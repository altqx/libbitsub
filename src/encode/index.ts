/**
 * `libbitsub/encode` — modern WASM graphical subtitle encoders (PGS, VobSub, Matroska `.mks`,
 * DVB-SUB), pure-Rust SRT/WebVTT/ASS text rasterizer, and cross-format subtitle transcoders.
 *
 * @module
 */

// WASM loader
export {
  initEncodeWasm,
  isEncodeWasmInitialized,
  getEncodeWasm,
  getCompiledEncodeWasmModule,
  getEncodeWasmUrl,
  getEncodeWasmGlueUrl,
  type EncodeWasmModule
} from './wasm'

// Stateful & incremental encoders + text/ASS engine
export {
  PgsEncoder,
  VobSubEncoder,
  MksEncoder,
  DvbEncoder,
  TextSubtitleEngine,
  encodePgs,
  encodeVobSub,
  encodeVobSubRawTrack,
  encodeVobSubMks,
  encodeVobSubMksMulti,
  encodeDvb,
  encodeDvbRawPackets,
  encodeTextToPgs,
  encodeTextToVobSub,
  encodeTextToMks,
  encodeTextToDvb,
  transcodeSubtitles
} from './encoders'

// Normalization helpers
export {
  normalizeBitmapSource,
  normalizeRegionInput,
  normalizeCueInput,
  normalizePaletteRgb,
  normalizePaletteRgba,
  parseColorToRgbaU32,
  DEFAULT_MAX_SPU_BYTES
} from './internal'

// Web Worker offload
export {
  SubtitleEncoderWorker,
  isEncodeWorkerAvailable,
  getSharedEncodeWorker,
  disposeSharedEncodeWorker
} from './worker'

// Types
export type {
  BitmapSource,
  ColorMatrix,
  DitherMode,
  DvbBitDepth,
  DvbEncodeOptions,
  DvbFraming,
  DvbRawCuePacket,
  EncodeCueBase,
  EncodeCueInput,
  EncodeCueWithBitmap,
  EncodeCueWithRegions,
  EncodeCueWithSubtitleData,
  EncodeExecutionOptions,
  EncodedVobSub,
  EncodeIndexedRegionInput,
  EncodeProgressEvent,
  EncodeRegionInput,
  EncodeRgbaRegionInput,
  FadeSpec,
  MksCompression,
  MksEncodeOptions,
  MksTrackInput,
  PgsEncodeOptions,
  PgsFrameRate,
  PlainTextCueInput,
  RawVobSubPacket,
  RawVobSubTrack,
  RenderedTextCue,
  RenderedTextRegion,
  TextBorderStyle,
  TextColorInput,
  TextFormat,
  TextRenderOptions,
  TextStyleOptions,
  TextToDvbOptions,
  TextToMksOptions,
  TextToPgsOptions,
  TextToVobSubOptions,
  TimelineMode,
  TranscodeOptionsByTarget,
  TranscodeResultByTarget,
  TranscodeSource,
  TranscodeTarget,
  TranscodeToMksOptions,
  VobSubEncodeOptions
} from './types'
