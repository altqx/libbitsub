/**
 * High-performance WASM renderer for graphical subtitles (PGS, VobSub, and DVB).
 *
 * High-level video overlay renderers, low-level parsers, capability probes,
 * and frame-export helpers.
 *
 * @module
 */

// High-level video-integrated renderers (compatible with old libpgs-js API)
export {
  PgsRenderer,
  DvbRenderer,
  VobSubRenderer,
  createAutoSubtitleRenderer,
  type VideoSubtitleOptions,
  type VideoVobSubOptions,
  type SubtitleRendererStats
} from './wrapper'

// Low-level parsers for programmatic use
export { PgsParser, DvbParser, VobSubParserLowLevel, UnifiedSubtitleParser, openSubtitles } from './wrapper'

// Utility exports
export {
  initWasm,
  isWasmInitialized,
  getWasmVariant,
  type WasmVariant,
  isWebGPUSupported,
  isWorkerAvailable,
  isWorkerReady,
  warmup,
  ready,
  getRuntimeCapabilities,
  canUseWorkerOffscreenRender,
  isOffscreenCanvasSupported,
  isOffscreenCanvas2DSupported,
  isTransferControlToOffscreenSupported,
  isCanvas2DSupported,
  detectSubtitleFormat,
  fetchSubtitleAsset,
  fetchSubtitleText,
  probeRangeSupport,
  renderFrameData,
  toBlob,
  toCanvas,
  toImageBitmap,
  createSubtitleDiagnosticError,
  normalizeSubtitleError,
  SubtitleDiagnosticError,
  type AssetFetchOptions,
  type AssetFetchProgress,
  type AssetFetchStrategy,
  type AutoSubtitleSource,
  type AutoVideoSubtitleOptions,
  type LiveSubtitleRenderer,
  type OpenedSubtitles,
  type RangeProbeResult,
  type RuntimeCapabilities,
  type SubtitleAspectMode,
  type SubtitleCacheStats,
  type SubtitleCueBounds,
  type SubtitleCueMetadata,
  type SubtitleCueMetadataOptions,
  type SubtitleData,
  type SubtitleDiagnosticDetailValue,
  type SubtitleDiagnosticErrorCode,
  type SubtitleDiagnosticErrorLike,
  type SubtitleDiagnosticsOptions,
  type SubtitleDiagnosticWarning,
  type SubtitleDiagnosticWarningCode,
  type SubtitleCompositionData,
  type SubtitleDisplaySettings,
  type SubtitleFrameCanvasOptions,
  type SubtitleFrameCanvasTarget,
  type SubtitleFrameCropMode,
  type SubtitleFrameRenderOptions,
  type SubtitleRenderedFrameData,
  type SubtitleFormatName,
  type SubtitleHorizontalAlign,
  type SubtitleLastRenderInfo,
  type SubtitleParserMetadata,
  type SubtitlePresentPath,
  type SubtitleRendererBackend,
  type SubtitleRendererEvent,
  type SubtitleRendererStatsSnapshot,
  type SubtitleStreamChunk,
  type SubtitleSynchronizationMode
} from './wrapper'

// WASM types
export type { RenderResult, SubtitleFrame, VobSubFrame } from './wrapper'

// Legacy aliases
export { PGSRenderer, VobsubRenderer, UnifiedSubtitleRenderer } from './wrapper'
