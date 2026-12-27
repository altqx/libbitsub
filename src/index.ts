/**
 * High-performance WASM renderer for graphical subtitles (PGS, VobSub, and DVB).
 *
 * High-level video overlay renderers, low-level parsers, capability probes,
 * and frame-export helpers.
 *
 * @module
 */

export type {
  AssetFetchStrategy,
  AutoSubtitleSource,
  AutoVideoSubtitleOptions,
  LiveSubtitleRenderer,
  OpenedSubtitles,
  SubtitleAspectMode,
  SubtitleCacheStats,
  SubtitleFrameCanvasOptions,
  SubtitleFrameCanvasTarget,
  SubtitleFrameCropMode,
  SubtitleFrameRenderOptions,
  SubtitleRenderedFrameData,
  SubtitleCueBounds,
  SubtitleCueMetadata,
  SubtitleCueMetadataOptions,
  SubtitleData,
  SubtitleDiagnosticDetailValue,
  SubtitleDiagnosticErrorCode,
  SubtitleDiagnosticErrorLike,
  SubtitleDiagnosticsOptions,
  SubtitleDiagnosticWarning,
  SubtitleDiagnosticWarningCode,
  SubtitleCompositionData,
  SubtitleDisplaySettings,
  SubtitleFormatName,
  SubtitleHorizontalAlign,
  SubtitleLastRenderInfo,
  SubtitleParserMetadata,
  SubtitleRendererBackend,
  SubtitleRendererEvent,
  SubtitleRendererStatsSnapshot,
  SubtitleSynchronizationMode,
  SubtitleStreamChunk,
  RuntimeCapabilities,
  SubtitlePresentPath,
  VideoSubtitleOptions,
  VideoVobSubOptions,
  RenderResult,
  SubtitleFrame,
  VobSubFrame
} from './ts/types'

export { SubtitleDiagnosticError, createSubtitleDiagnosticError, normalizeSubtitleError } from './ts/diagnostics'

export { initWasm, isWasmInitialized, getWasmVariant, type WasmVariant } from './ts/wasm'

export { warmup, ready, isWorkerAvailable, isWorkerReady } from './ts/worker'

export { isWebGPUSupported } from './ts/webgpu-renderer'

export {
  getRuntimeCapabilities,
  canUseWorkerOffscreenRender,
  isOffscreenCanvasSupported,
  isOffscreenCanvas2DSupported,
  isTransferControlToOffscreenSupported,
  isCanvas2DSupported
} from './ts/capabilities'

export { PgsParser, DvbParser, VobSubParserLowLevel, UnifiedSubtitleParser, openSubtitles } from './ts/parsers'

export { renderFrameData, toBlob, toCanvas, toImageBitmap } from './ts/frame-export'

export {
  PgsRenderer,
  DvbRenderer,
  VobSubRenderer,
  createAutoSubtitleRenderer,
  type SubtitleRendererStats
} from './ts/renderers'

export { detectSubtitleFormat } from './ts/utils'

export {
  fetchSubtitleAsset,
  fetchSubtitleText,
  probeRangeSupport,
  type AssetFetchOptions,
  type AssetFetchProgress,
  type RangeProbeResult
} from './ts/range-loader'

import { PgsRenderer as _PgsRenderer, VobSubRenderer as _VobSubRenderer } from './ts/renderers'
import { UnifiedSubtitleParser as _UnifiedSubtitleParser } from './ts/parsers'

/** @deprecated Use PgsRenderer instead */
export const PGSRenderer = _PgsRenderer

/** @deprecated Use VobSubRenderer instead */
export const VobsubRenderer = _VobSubRenderer

/** @deprecated Use UnifiedSubtitleParser instead */
export const UnifiedSubtitleRenderer = _UnifiedSubtitleParser
