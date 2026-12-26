/**
 * TypeScript wrapper for the libbitsub Rust rendering engine.
 * Provides a compatible API with the original libpgs-js implementation.
 */

// Re-export all types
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

// Re-export WASM management
export { initWasm, isWasmInitialized, getWasmVariant, type WasmVariant } from './ts/wasm'

export { warmup, ready, isWorkerAvailable, isWorkerReady } from './ts/worker'

// Re-export WebGPU utilities
export { isWebGPUSupported } from './ts/webgpu-renderer'

export {
  getRuntimeCapabilities,
  canUseWorkerOffscreenRender,
  isOffscreenCanvasSupported,
  isOffscreenCanvas2DSupported,
  isTransferControlToOffscreenSupported,
  isCanvas2DSupported
} from './ts/capabilities'

// Re-export parsers
export { PgsParser, DvbParser, VobSubParserLowLevel, UnifiedSubtitleParser, openSubtitles } from './ts/parsers'

// Re-export frame export helpers
export { renderFrameData, toBlob, toCanvas, toImageBitmap } from './ts/frame-export'

// Re-export renderers
export {
  PgsRenderer,
  DvbRenderer,
  VobSubRenderer,
  createAutoSubtitleRenderer,
  type SubtitleRendererStats
} from './ts/renderers'

// Re-export format detection utilities
export { detectSubtitleFormat } from './ts/utils'

export {
  fetchSubtitleAsset,
  fetchSubtitleText,
  probeRangeSupport,
  type AssetFetchOptions,
  type AssetFetchProgress,
  type RangeProbeResult
} from './ts/range-loader'

// =============================================================================
// Legacy Aliases (for backward compatibility)
// =============================================================================

import { PgsRenderer as _PgsRenderer, VobSubRenderer as _VobSubRenderer } from './ts/renderers'
import { UnifiedSubtitleParser as _UnifiedSubtitleParser } from './ts/parsers'

/** @deprecated Use PgsRenderer instead */
export const PGSRenderer = _PgsRenderer

/** @deprecated Use VobSubRenderer instead */
export const VobsubRenderer = _VobSubRenderer

/** @deprecated Use UnifiedSubtitleParser instead */
export const UnifiedSubtitleRenderer = _UnifiedSubtitleParser
