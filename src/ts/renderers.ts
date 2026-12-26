/**
 * High-level video-integrated subtitle renderers for libbitsub.
 * Handles canvas overlay, video sync, and subtitle fetching.
 */

import type {
  AssetFetchStrategy,
  AutoVideoSubtitleOptions,
  LiveSubtitleRenderer,
  SubtitleCacheStats,
  SubtitleCueBounds,
  SubtitleCueMetadata,
  SubtitleData,
  SubtitleDiagnosticWarning,
  SubtitleDisplaySettings,
  SubtitleLastRenderInfo,
  SubtitleParserMetadata,
  SubtitleRendererBackend,
  SubtitleRendererEvent,
  SubtitleStreamChunk,
  SubtitleSynchronizationMode,
  VideoSubtitleOptions,
  VideoVobSubOptions,
  WorkerRendererState
} from './types'
import {
  SubtitleDiagnosticError,
  createSubtitleDiagnosticError,
  createSubtitleWarning,
  formatSubtitleWarningForConsole,
  normalizeSubtitleError,
  warningFromRenderIssue
} from './diagnostics'
import {
  fetchByteRange,
  fetchSubtitleAsset,
  fetchSubtitleText,
  probeRangeSupport,
  type AssetFetchOptions,
  type AssetFetchProgress,
  type RangeProbeResult
} from './range-loader'
import { initWasm } from './wasm'
import { getOrCreateWorker, sendToWorker } from './worker'
import { canUseWorkerOffscreenRender } from './capabilities'
import {
  binarySearchTimestamp,
  convertFrameData,
  createWorkerSessionId,
  createWorkerState,
  detectSubtitleFormat,
  getSubtitleBounds,
  isMksSource,
  setCacheLimit as applyCacheLimit,
  setCachedFrame,
  spliceTimestamps
} from './utils'
import { PgsParser, DvbParser, VobSubParserLowLevel } from './parsers'
import { WebGPURenderer, isWebGPUSupported } from './webgpu-renderer'
import { WebGL2Renderer, isWebGL2Supported } from './webgl2-renderer'
import { VideoFrameScheduler, supportsFrameAwareSync, type VideoFrameTick } from './video-frame-scheduler'

/** Default display settings */
const DEFAULT_DISPLAY_SETTINGS: SubtitleDisplaySettings = {
  scale: 1.0,
  aspectMode: 'stretch',
  verticalOffset: 0,
  horizontalOffset: 0,
  horizontalAlign: 'center',
  bottomPadding: 0,
  safeArea: 0,
  opacity: 1.0
}

/** Minimum `.sub` file size (1 MiB) before activating IDX-guided on-demand HTTP Range mode. */
const ON_DEMAND_VOBSUB_MIN_BYTES = 1 * 1024 * 1024
/** Coalesced HTTP Range window size (256 KiB) per on-demand VobSub fetch. */
const ON_DEMAND_VOBSUB_WINDOW_BYTES = 256 * 1024
/** Fallback byte span (64 KiB) for the last cue in an `.idx` when no next filepos exists. */
const ON_DEMAND_VOBSUB_LAST_CUE_BYTES = 65_536
/** Maximum byte scan window (256 KiB) for a single VobSub SPU packet (matches Rust core). */
const ON_DEMAND_VOBSUB_MAX_CUE_BYTES = 262_144

function areFilePositionsValidForOnDemand(filePositions: Float64Array, totalBytes: number): boolean {
  if (filePositions.length === 0 || !Number.isFinite(totalBytes) || totalBytes <= 0) return false
  let prev = -1
  for (let i = 0; i < filePositions.length; i++) {
    const pos = filePositions[i]
    if (!Number.isFinite(pos) || pos < 0 || pos >= totalBytes || Math.floor(pos) !== pos) return false
    if (pos < prev) return false
    prev = pos
  }
  return true
}

interface SubtitleRenderLayout {
  scaleX: number
  scaleY: number
  shiftX: number
  shiftY: number
  opacity: number
}

interface RenderFrameOutcome {
  status: 'rendered' | 'cleared' | 'pending' | 'empty' | 'failed'
  data: SubtitleData | null
  warning: SubtitleDiagnosticWarning | null
}

interface OffscreenFrameMetadata {
  width: number | null
  height: number | null
  bounds: SubtitleCueBounds | null
  compositionCount: number
}

function createTransferableBuffer(data: Uint8Array, preserveSource: boolean): ArrayBuffer {
  if (
    !preserveSource &&
    data.buffer instanceof ArrayBuffer &&
    data.byteOffset === 0 &&
    data.byteLength === data.buffer.byteLength
  ) {
    return data.buffer
  }

  return data.slice().buffer
}

/** Performance statistics for subtitle renderer */
export interface SubtitleRendererStats {
  /** Total frames rendered since initialization */
  framesRendered: number
  /** Frames dropped due to slow rendering */
  framesDropped: number
  /** Average render time in milliseconds */
  avgRenderTime: number
  /** Maximum render time in milliseconds */
  maxRenderTime: number
  /** Minimum render time in milliseconds */
  minRenderTime: number
  /** Last render time in milliseconds */
  lastRenderTime: number
  /** Current FPS (renders per second) */
  renderFps: number
  /** Whether rendering is using web worker */
  usingWorker: boolean
  /** Number of cached frames */
  cachedFrames: number
  /** Number of pending renders */
  pendingRenders: number
  /** Total subtitle entries/display sets */
  totalEntries: number
  /** Current subtitle index being displayed */
  currentIndex: number
  /** Active video synchronization clock */
  syncMode: SubtitleSynchronizationMode
}

/**
 * Base class for video-integrated subtitle renderers.
 * Handles canvas overlay, video sync, and subtitle fetching.
 */
abstract class BaseVideoSubtitleRenderer {
  protected video: HTMLVideoElement
  protected readonly format: 'pgs' | 'vobsub' | 'dvb'
  protected subUrl?: string
  protected subContent?: ArrayBuffer
  protected canvas: HTMLCanvasElement | null = null
  private readonly providedCanvas: HTMLCanvasElement | null
  private readonly requestedContainer: HTMLElement | ShadowRoot | null
  private overlayContainer: HTMLElement | ShadowRoot | null = null
  private ownsCanvas = false
  private readonly devicePixelRatioCap: number | null
  private readonly backendOption: SubtitleRendererBackend | 'auto'
  protected ctx: CanvasRenderingContext2D | null = null
  private frameScheduler: VideoFrameScheduler | null = null
  protected isLoaded: boolean = false
  protected lastRenderedIndex: number = -1
  protected lastRenderedTime: number = -1
  protected disposed: boolean = false
  protected resizeObserver: ResizeObserver | null = null
  protected tempCanvas: HTMLCanvasElement | null = null
  protected tempCtx: CanvasRenderingContext2D | null = null
  protected lastRenderedData: SubtitleData | null = null
  /** Clear the canvas instead of holding the previous cue while the next bitmap decodes. */
  protected clearStaleWhilePending = false
  protected lastCueIndex: number | null = null
  protected currentCueMetadata: SubtitleCueMetadata | null = null
  protected parserMetadata: SubtitleParserMetadata | null = null

  /** Display settings for subtitle rendering */
  protected displaySettings: SubtitleDisplaySettings = { ...DEFAULT_DISPLAY_SETTINGS }
  private _timeOffset: number = 0
  protected cacheLimit: number = 24
  protected prefetchBefore: number = 0
  protected prefetchAfter: number = 0
  protected streamingLoad: boolean = true
  protected rangeRequests: boolean = true
  protected maxSubtitleBytes?: number
  /** Aborted on dispose to cancel in-flight subtitle downloads. */
  private readonly lifecycle = new AbortController()
  protected onEvent?: (event: SubtitleRendererEvent) => void
  protected onWarning?: (warning: SubtitleDiagnosticWarning) => void
  protected currentRendererBackend: SubtitleRendererBackend | null = null
  protected readonly debug: boolean
  protected lastRenderInfo: SubtitleLastRenderInfo | null = null

  private loadedMetadataHandler: (() => void) | null = null
  private seekedHandler: (() => void) | null = null
  /** Window resize fallback for engines without ResizeObserver (Chromium < 64). */
  private windowResizeHandler: (() => void) | null = null
  private initPromise: Promise<void> | null = null

  // WebGPU renderer (optional, falls back to WebGL2 then Canvas2D)
  protected webgpuRenderer: WebGPURenderer | null = null
  protected useWebGPU: boolean = false
  protected onWebGPUFallback?: () => void

  // WebGL2 renderer (optional, falls back to Canvas2D)
  protected webgl2Renderer: WebGL2Renderer | null = null
  protected useWebGL2: boolean = false
  protected onWebGL2Fallback?: () => void

  protected readonly offscreenRenderOption: boolean
  protected readonly frameAwareSync: boolean
  protected pendingWorkerOffscreen = false
  protected useWorkerOffscreen = false
  protected canvasPixelWidth = 1
  protected canvasPixelHeight = 1
  private presentationToken = 0
  private offscreenAttachPromise: Promise<void> | null = null
  private offscreenTransferPending = false
  private offscreenFrameMetadata = new Map<number, OffscreenFrameMetadata>()
  private lastSynchronizedTime: number | null = null
  private lastPresentedFrames: number | null = null

  // Performance tracking
  protected perfStats = {
    framesRendered: 0,
    framesDropped: 0,
    renderTimes: [] as number[],
    lastRenderTime: 0,
    fpsTimestamps: [] as number[],
    lastFrameTime: 0
  }

  constructor(options: VideoSubtitleOptions, format: 'pgs' | 'vobsub' | 'dvb') {
    this.video = options.video
    this.format = format
    this.subUrl = options.subUrl
    this.subContent = options.subContent
    this.providedCanvas = options.canvas ?? null
    this.requestedContainer = options.container ?? null
    this.devicePixelRatioCap =
      options.devicePixelRatioCap !== undefined &&
      Number.isFinite(options.devicePixelRatioCap) &&
      options.devicePixelRatioCap > 0
        ? options.devicePixelRatioCap
        : null
    this.backendOption = options.backend ?? 'auto'
    this.onWebGPUFallback = options.onWebGPUFallback
    this.onWebGL2Fallback = options.onWebGL2Fallback
    this.offscreenRenderOption = options.offscreenRender !== false
    this.frameAwareSync = options.frameAwareSync !== false
    this.onEvent = options.onEvent
    this.onWarning = options.onWarning
    this.debug = Boolean(options.debug)
    this.displaySettings = { ...DEFAULT_DISPLAY_SETTINGS, ...options.displaySettings }
    this.timeOffset = options.timeOffset ?? 0
    this.cacheLimit = Math.max(0, Math.floor(options.cacheLimit ?? 24))
    this.prefetchBefore = Math.max(0, Math.floor(options.prefetchWindow?.before ?? 0))
    this.prefetchAfter = Math.max(0, Math.floor(options.prefetchWindow?.after ?? 0))
    this.streamingLoad = options.streamingLoad !== false
    this.rangeRequests = options.rangeRequests !== false
    this.maxSubtitleBytes = options.maxSubtitleBytes
  }

  /** Fetch options bound to this renderer's lifetime and download budget. */
  protected fetchOptions(preferRange: boolean, onProgress?: (progress: AssetFetchProgress) => void): AssetFetchOptions {
    return { preferRange, onProgress, signal: this.lifecycle.signal, maxBytes: this.maxSubtitleBytes }
  }

  /** AbortSignal tied to this renderer's lifetime (aborted on dispose). */
  protected get lifecycleSignal(): AbortSignal {
    return this.lifecycle.signal
  }

  /** Dispose this renderer's parser in the shared worker, if a session was started. */
  protected releaseWorkerSession(state: WorkerRendererState): void {
    state.workerReady = false
    const sessionId = state.sessionId
    if (!sessionId) return
    const type = this.format === 'pgs' ? 'disposePgs' : this.format === 'dvb' ? 'disposeDvb' : 'disposeVobSub'
    sendToWorker({ type, sessionId }).catch(() => {})
  }

  protected emitLoadProgress(
    format: 'pgs' | 'vobsub' | 'dvb',
    progress: AssetFetchProgress,
    indexedCues: number
  ): void {
    this.emitEvent({
      type: 'load-progress',
      format,
      loadedBytes: progress.loaded,
      totalBytes: progress.total,
      ratio: progress.ratio,
      strategy: progress.strategy,
      rangeSupported: progress.rangeSupported,
      indexedCues
    })
  }

  protected emitIndexed(format: 'pgs' | 'vobsub' | 'dvb', metadata: SubtitleParserMetadata, partial: boolean): void {
    this.emitEvent({ type: 'indexed', format, metadata, partial })
  }

  protected memoryProgress(byteLength: number): AssetFetchProgress {
    return {
      loaded: byteLength,
      total: byteLength,
      ratio: 1,
      rangeSupported: false,
      strategy: 'memory'
    }
  }

  /** Get current display settings */
  getDisplaySettings(): SubtitleDisplaySettings {
    return { ...this.displaySettings }
  }

  /** Time offset in seconds added to the active video clock for subtitle lookup. */
  get timeOffset(): number {
    return this._timeOffset
  }

  set timeOffset(value: number) {
    if (value === this._timeOffset) return
    this._timeOffset = value
    this.invalidatePresentation()
    this.lastSynchronizedTime = null
    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

  /** Get performance statistics */
  abstract getStats(): SubtitleRendererStats

  /** Get cache-related diagnostics for the active renderer session. */
  getCacheStats(): SubtitleCacheStats {
    const state = this.getWorkerRendererState()

    return {
      cacheLimit: this.cacheLimit,
      cachedFrames: state.frameCache.size,
      pendingRenders: state.pendingRenders.size,
      totalEntries: state.timestamps.length,
      usingWorker: state.useWorker && state.workerReady,
      workerReady: state.workerReady,
      sessionId: state.sessionId
    }
  }

  /** Get the most recent render attempt when debug mode is enabled. */
  getLastRenderInfo(): SubtitleLastRenderInfo | null {
    if (!this.lastRenderInfo) return null

    return {
      ...this.lastRenderInfo,
      cache: { ...this.lastRenderInfo.cache },
      cue: this.lastRenderInfo.cue ? { ...this.lastRenderInfo.cue } : null
    }
  }

  /** Get parser metadata for the active subtitle track. */
  getMetadata(): SubtitleParserMetadata | null {
    return this.parserMetadata
  }

  /** Get the most recently displayed cue metadata. */
  getCurrentCueMetadata(): SubtitleCueMetadata | null {
    return this.currentCueMetadata
  }

  /** Get cue metadata for the specified index. */
  getCueMetadata(index: number): SubtitleCueMetadata | null {
    return this.buildCueMetadata(index)
  }

  /** Get the configured frame-cache limit. */
  getCacheLimit(): number {
    return this.cacheLimit
  }

  /** Get base stats common to all renderers */
  protected getBaseStats(): Omit<
    SubtitleRendererStats,
    'usingWorker' | 'cachedFrames' | 'pendingRenders' | 'totalEntries'
  > {
    const now = performance.now()
    // Clean up old FPS timestamps (keep last second)
    this.perfStats.fpsTimestamps = this.perfStats.fpsTimestamps.filter((t) => now - t < 1000)

    const renderTimes = this.perfStats.renderTimes
    const avgRenderTime = renderTimes.length > 0 ? renderTimes.reduce((a, b) => a + b, 0) / renderTimes.length : 0
    const maxRenderTime = renderTimes.length > 0 ? Math.max(...renderTimes) : 0
    const minRenderTime = renderTimes.length > 0 ? Math.min(...renderTimes) : 0

    return {
      framesRendered: this.perfStats.framesRendered,
      framesDropped: this.perfStats.framesDropped,
      avgRenderTime: Math.round(avgRenderTime * 100) / 100,
      maxRenderTime: Math.round(maxRenderTime * 100) / 100,
      minRenderTime: Math.round(minRenderTime * 100) / 100,
      lastRenderTime: Math.round(this.perfStats.lastRenderTime * 100) / 100,
      renderFps: this.perfStats.fpsTimestamps.length,
      currentIndex: this.lastRenderedIndex,
      syncMode: this.getSynchronizationMode()
    }
  }

  /** Get the active video synchronization clock. */
  getSynchronizationMode(): SubtitleSynchronizationMode {
    if (this.frameScheduler) return this.frameScheduler.mode
    return supportsFrameAwareSync(this.video, this.frameAwareSync) ? 'video-frame' : 'animation-frame'
  }

  /** Set display settings and force re-render */
  setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void {
    const nextSettings = {
      ...this.displaySettings,
      ...settings
    }

    nextSettings.scale = Math.max(0.1, Math.min(3.0, nextSettings.scale))
    if (!['stretch', 'contain', 'cover'].includes(nextSettings.aspectMode)) {
      nextSettings.aspectMode = DEFAULT_DISPLAY_SETTINGS.aspectMode
    }
    nextSettings.verticalOffset = Math.max(-50, Math.min(50, nextSettings.verticalOffset))
    nextSettings.horizontalOffset = Math.max(-50, Math.min(50, nextSettings.horizontalOffset))
    nextSettings.bottomPadding = Math.max(0, Math.min(50, nextSettings.bottomPadding))
    nextSettings.safeArea = Math.max(0, Math.min(25, nextSettings.safeArea))
    nextSettings.opacity = Math.max(0, Math.min(1, nextSettings.opacity))

    const changed = JSON.stringify(nextSettings) !== JSON.stringify(this.displaySettings)
    this.displaySettings = nextSettings

    // Force re-render if settings changed
    if (changed) {
      this.invalidatePresentation()
      this.lastRenderedIndex = -1
      this.lastRenderedTime = -1
      this.renderPausedFrame()
    }
  }

  /** Reset display settings to defaults */
  resetDisplaySettings(): void {
    this.displaySettings = { ...DEFAULT_DISPLAY_SETTINGS }
    this.invalidatePresentation()
    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

  /** Start initialization. */
  protected startInit(): void {
    this.initPromise = this.init()
    this.initPromise.catch((error) => {
      if (this.disposed) return
      this.emitEvent({
        type: 'error',
        format: this.format,
        error: normalizeSubtitleError(error, { format: this.format })
      })
    })
  }

  /** Wait for canvas, parser, and worker initialization before accepting pushed data. */
  protected async waitUntilInitialized(): Promise<void> {
    await this.initPromise
    if (this.disposed) {
      throw new Error(`${this.format.toUpperCase()} renderer has been disposed`)
    }
  }

  /** Re-run cue selection after a live stream mutation. */
  protected refreshStreamPresentation(): void {
    this.invalidatePresentation()
    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

  /** Clear the currently presented cue after a live stream reset. */
  protected clearStreamPresentation(): void {
    this.invalidatePresentation()
    this.lastSynchronizedTime = null
    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.lastRenderedData = null
    this.lastCueIndex = null
    this.currentCueMetadata = null
    this.lastRenderInfo = null
    this.offscreenFrameMetadata.clear()

    const state = this.getWorkerRendererState()
    if (this.useWorkerOffscreen && state.workerReady && state.sessionId) {
      sendToWorker({ type: 'clearOffscreenCanvas', sessionId: state.sessionId }).catch(() => {})
    } else if (this.useWebGPU && this.webgpuRenderer) {
      this.webgpuRenderer.clear()
    } else if (this.useWebGL2 && this.webgl2Renderer) {
      this.webgl2Renderer.clear()
    } else if (this.ctx && this.canvas) {
      this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height)
    }

    this.emitEvent({ type: 'cue-change', cue: null })
  }

  /** Initialize the renderer. */
  protected async init(): Promise<void> {
    await initWasm()
    if (this.disposed) return
    this.createCanvas()
    await new Promise((resolve) => setTimeout(resolve, 0))
    if (this.disposed) return
    await this.loadSubtitles()
    // Loading may have created parsers or worker sessions after dispose() ran;
    // dispose again to release them.
    if (this.disposed) return this.dispose()
    await this.ensureWorkerOffscreenAttached()
    if (this.disposed) return this.dispose()
    this.startRenderLoop()
  }

  protected shouldPreferWorkerOffscreen(): boolean {
    return !this.providedCanvas && this.offscreenRenderOption && canUseWorkerOffscreenRender()
  }

  protected isWorkerOffscreenPresent(): boolean {
    return this.useWorkerOffscreen
  }

  private getDefaultContainer(): HTMLElement | ShadowRoot | null {
    if (this.video.parentElement) return this.video.parentElement

    const parent = this.video.parentNode
    if (parent && 'appendChild' in parent && 'host' in parent) {
      return parent as ShadowRoot
    }

    return null
  }

  private getContainerElement(container: HTMLElement | ShadowRoot): HTMLElement {
    return 'host' in container ? (container.host as HTMLElement) : container
  }

  private getCanvasParent(canvas: HTMLCanvasElement): ParentNode | null {
    return canvas.parentNode ?? canvas.parentElement
  }

  private removeOwnedCanvas(): void {
    if (!this.ownsCanvas || !this.canvas) return
    this.getCanvasParent(this.canvas)?.removeChild(this.canvas)
  }

  private mountOverlayCanvas(canvas: HTMLCanvasElement): void {
    if (!canvas.style.position) canvas.style.position = 'absolute'
    if (!canvas.style.pointerEvents) canvas.style.pointerEvents = 'none'
    if (!canvas.style.zIndex) canvas.style.zIndex = '10'

    const existingContainer = this.getCanvasParent(canvas)
    const container =
      this.requestedContainer ??
      (existingContainer &&
      'appendChild' in existingContainer &&
      ('style' in existingContainer || 'host' in existingContainer)
        ? (existingContainer as HTMLElement | ShadowRoot)
        : this.getDefaultContainer())

    this.overlayContainer = container
    if (!container) return

    const containerElement = this.getContainerElement(container)
    if (window.getComputedStyle(containerElement).position === 'static') {
      containerElement.style.position = 'relative'
    }
    if (this.getCanvasParent(canvas) !== container) {
      container.appendChild(canvas)
    }
  }

  private selectBackend(): void {
    if (this.backendOption === 'webgpu') {
      void this.initWebGPU(false)
      return
    }
    if (this.backendOption === 'webgl2') {
      void this.initWebGL2(false)
      return
    }
    if (this.backendOption === 'worker-offscreen') {
      this.pendingWorkerOffscreen = true
      return
    }
    if (this.backendOption === 'canvas2d') {
      this.initCanvas2D()
      return
    }

    if (isWebGPUSupported()) {
      void this.initWebGPU()
    } else if (isWebGL2Supported()) {
      void this.initWebGL2()
    } else if (this.shouldPreferWorkerOffscreen()) {
      this.pendingWorkerOffscreen = true
    } else {
      this.initCanvas2D()
    }
  }

  /** Create the canvas overlay positioned over the video. */
  protected createCanvas(): void {
    this.canvas = this.providedCanvas ?? document.createElement('canvas')
    this.ownsCanvas = !this.providedCanvas
    this.mountOverlayCanvas(this.canvas)
    this.selectBackend()

    this.updateCanvasSize()

    if (typeof ResizeObserver === 'function') {
      this.resizeObserver = new ResizeObserver(() => this.updateCanvasSize())
      this.resizeObserver.observe(this.video)
    } else {
      this.windowResizeHandler = () => this.updateCanvasSize()
      window.addEventListener('resize', this.windowResizeHandler)
    }
    this.loadedMetadataHandler = () => this.updateCanvasSize()
    this.seekedHandler = () => {
      this.invalidatePresentation()
      this.lastRenderedIndex = -1
      this.lastRenderedTime = -1
      this.lastSynchronizedTime = null
      this.lastRenderedData = null
      this.offscreenFrameMetadata.clear()
      this.onSeek()
      this.renderPausedFrame()
    }
    this.video.addEventListener('loadedmetadata', this.loadedMetadataHandler)
    this.video.addEventListener('resize', this.loadedMetadataHandler)
    this.video.addEventListener('seeked', this.seekedHandler)
  }

  private preferWorkerOffscreenOrCanvas2D(): void {
    if (this.backendOption === 'auto' && this.shouldPreferWorkerOffscreen()) {
      this.pendingWorkerOffscreen = true
      const state = this.getWorkerRendererState()
      if (state.useWorker && state.workerReady && state.sessionId) {
        void this.ensureWorkerOffscreenAttached()
      }
      return
    }
    this.initCanvas2D()
  }

  protected ensureWorkerOffscreenAttached(): Promise<void> {
    if (this.disposed) return Promise.resolve()
    if (this.offscreenAttachPromise) return this.offscreenAttachPromise
    if (!this.pendingWorkerOffscreen || !this.canvas) return Promise.resolve()

    const state = this.getWorkerRendererState()
    if (!state.useWorker || !state.workerReady || !state.sessionId) {
      this.pendingWorkerOffscreen = false
      this.initCanvas2D()
      this.updateCanvasSize()
      return Promise.resolve()
    }

    const sessionId = state.sessionId
    this.pendingWorkerOffscreen = false
    this.offscreenTransferPending = true

    let attachPromise: Promise<void>
    attachPromise = this.attachWorkerOffscreen(sessionId).finally(() => {
      this.offscreenTransferPending = false
      if (this.offscreenAttachPromise === attachPromise) {
        this.offscreenAttachPromise = null
      }
    })
    this.offscreenAttachPromise = attachPromise
    return attachPromise
  }

  private async attachWorkerOffscreen(sessionId: string): Promise<void> {
    try {
      const transferableCanvas = this.canvas as HTMLCanvasElement & {
        transferControlToOffscreen: () => OffscreenCanvas
      }
      const offscreen = transferableCanvas.transferControlToOffscreen()
      const attachResponse = await sendToWorker({
        type: 'attachOffscreenCanvas',
        sessionId,
        canvas: offscreen
      })
      if (attachResponse.type === 'error') {
        throw new Error(attachResponse.message)
      }
      if (attachResponse.type !== 'offscreenAttached') {
        throw new Error('Worker OffscreenCanvas attach failed')
      }
      if (this.disposed) {
        await sendToWorker({ type: 'detachOffscreenCanvas', sessionId })
        return
      }

      this.useWorkerOffscreen = true
      this.emitRendererBackend('worker-offscreen')

      await sendToWorker({
        type: 'resizeOffscreenCanvas',
        sessionId,
        width: this.canvasPixelWidth,
        height: this.canvasPixelHeight
      })
    } catch (error) {
      this.offscreenTransferPending = false
      this.useWorkerOffscreen = false
      if (this.disposed) return
      this.recreateCanvasForMainThreadFallback()
      this.emitWarning(
        createSubtitleWarning(
          'WORKER_FALLBACK',
          'Worker OffscreenCanvas present unavailable; falling back to main-thread Canvas2D.',
          {
            format: this.format,
            details: { reason: error instanceof Error ? error.message : String(error) }
          }
        )
      )
    }
    if (this.useWorkerOffscreen) this.reconcileBackendPresentation()
  }

  private recreateCanvasForMainThreadFallback(): void {
    this.removeOwnedCanvas()
    this.canvas = document.createElement('canvas')
    this.ownsCanvas = true
    this.mountOverlayCanvas(this.canvas)
    this.initCanvas2D()
    this.updateCanvasSize()
    if (!this.tempCanvas) {
      this.tempCanvas = document.createElement('canvas')
      this.tempCtx = this.tempCanvas.getContext('2d')
    }
  }

  private fallbackFromWorkerOffscreen(reason: string): void {
    if (!this.useWorkerOffscreen || this.disposed) return

    const state = this.getWorkerRendererState()
    this.invalidatePresentation()
    this.useWorkerOffscreen = false
    this.pendingWorkerOffscreen = false
    this.offscreenFrameMetadata.clear()
    if (state.sessionId) {
      sendToWorker({ type: 'detachOffscreenCanvas', sessionId: state.sessionId }).catch(() => {})
    }
    this.recreateCanvasForMainThreadFallback()
    this.lastRenderedIndex = -2
    this.lastRenderedTime = -1
    this.emitWarning(
      createSubtitleWarning(
        'WORKER_FALLBACK',
        'Worker OffscreenCanvas present failed; falling back to main-thread Canvas2D.',
        {
          format: this.format,
          details: { reason }
        }
      )
    )
  }

  protected getOffscreenFrameMetadata(index: number): OffscreenFrameMetadata | null {
    return this.offscreenFrameMetadata.get(index) ?? null
  }

  protected clearOffscreenFrameMetadata(): void {
    this.offscreenFrameMetadata.clear()
  }

  protected emitEvent(event: SubtitleRendererEvent): void {
    this.onEvent?.(event)
  }

  protected emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)
    this.emitEvent({ type: 'warning', warning })

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
  }

  protected setParserMetadata(metadata: SubtitleParserMetadata | null): void {
    this.parserMetadata = metadata
    if (metadata) {
      this.emitEvent({ type: 'loaded', format: this.format, metadata })
    }
  }

  protected emitWorkerState(enabled: boolean, ready: boolean, sessionId: string | null, fallback = false): void {
    this.emitEvent({ type: 'worker-state', enabled, ready, sessionId, fallback })
  }

  protected emitCacheChange(cachedFrames: number, pendingRenders: number): void {
    this.emitEvent({ type: 'cache-change', cachedFrames, pendingRenders, cacheLimit: this.cacheLimit })
  }

  protected emitCueChange(cue: SubtitleCueMetadata | null): void {
    if (this.lastCueIndex === cue?.index && cue?.index !== undefined) {
      this.currentCueMetadata = cue
      return
    }

    this.lastCueIndex = cue?.index ?? null
    this.currentCueMetadata = cue
    this.emitEvent({ type: 'cue-change', cue })
  }

  protected emitRendererBackend(renderer: SubtitleRendererBackend): void {
    if (this.currentRendererBackend === renderer) return
    this.currentRendererBackend = renderer
    this.emitEvent({ type: 'renderer-change', renderer })
  }

  protected recordLastRenderInfo(info: SubtitleLastRenderInfo): void {
    if (!this.debug) return
    this.lastRenderInfo = info
  }

  /** Initialize WebGPU renderer. */
  private async initWebGPU(allowBackendFallback = true): Promise<void> {
    if (this.disposed) return
    let renderer: WebGPURenderer | null = null
    try {
      renderer = new WebGPURenderer()
      this.webgpuRenderer = renderer
      await renderer.init()

      if (this.disposed || !this.canvas) {
        renderer.destroy()
        return
      }

      const bounds = this.getVideoContentBounds()
      const pixelRatio = this.getDevicePixelRatio()
      const width = Math.max(1, bounds.width * pixelRatio)
      const height = Math.max(1, bounds.height * pixelRatio)

      await renderer.setCanvas(this.canvas, width, height)
      if (this.disposed) {
        renderer.destroy()
        return
      }
    } catch (error) {
      renderer?.destroy()
      if (this.disposed) return
      this.webgpuRenderer = null
      this.useWebGPU = false
      this.onWebGPUFallback?.()
      if (this.disposed) return
      if (allowBackendFallback && isWebGL2Supported()) {
        void this.initWebGL2()
      } else {
        this.preferWorkerOffscreenOrCanvas2D()
      }
      return
    }
    this.useWebGPU = true
    this.emitRendererBackend('webgpu')
    this.reconcileBackendPresentation()
  }

  /** Initialize WebGL2 renderer. */
  private async initWebGL2(allowBackendFallback = true): Promise<void> {
    if (this.disposed) return
    let renderer: WebGL2Renderer | null = null
    try {
      renderer = new WebGL2Renderer()
      this.webgl2Renderer = renderer
      await renderer.init()

      if (this.disposed || !this.canvas) {
        renderer.destroy()
        return
      }

      const bounds = this.getVideoContentBounds()
      const pixelRatio = this.getDevicePixelRatio()
      const width = Math.max(1, bounds.width * pixelRatio)
      const height = Math.max(1, bounds.height * pixelRatio)

      await renderer.setCanvas(this.canvas, width, height)
      if (this.disposed) {
        renderer.destroy()
        return
      }
    } catch (error) {
      renderer?.destroy()
      if (this.disposed) return
      this.webgl2Renderer = null
      this.useWebGL2 = false
      this.onWebGL2Fallback?.()
      if (this.disposed) return
      if (allowBackendFallback) {
        this.preferWorkerOffscreenOrCanvas2D()
      } else {
        this.initCanvas2D()
      }
      return
    }
    this.useWebGL2 = true
    this.emitRendererBackend('webgl2')
    this.reconcileBackendPresentation()
  }

  /** Initialize Canvas2D renderer. */
  private initCanvas2D(): void {
    if (this.disposed || !this.canvas) return
    this.ctx = this.canvas.getContext('2d')
    this.useWebGPU = false
    this.useWebGL2 = false
    this.emitRendererBackend('canvas2d')
    this.reconcileBackendPresentation()
  }

  /** A cue decoded before backend startup has not yet reached the canvas. */
  private reconcileBackendPresentation(): void {
    if (this.disposed) return
    this.invalidatePresentation()
    this.lastRenderedIndex = -2
    this.lastRenderedTime = -1
    // Loading creates the temporary drawing canvas before starting presentation.
    if (this.frameScheduler) this.renderPausedFrame()
  }

  /** Called when video seeks. */
  protected onSeek(): void {}

  private getDevicePixelRatio(): number {
    const devicePixelRatio =
      Number.isFinite(window.devicePixelRatio) && window.devicePixelRatio > 0 ? window.devicePixelRatio : 1
    return this.devicePixelRatioCap === null ? devicePixelRatio : Math.min(devicePixelRatio, this.devicePixelRatioCap)
  }

  private getCanvasMountOffset(): { x: number; y: number } {
    if (!this.overlayContainer) return { x: 0, y: 0 }

    const containerElement = this.getContainerElement(this.overlayContainer)
    if (typeof containerElement.getBoundingClientRect !== 'function') return { x: 0, y: 0 }

    const videoRect = this.video.getBoundingClientRect()
    const containerRect = containerElement.getBoundingClientRect()
    return {
      x: (videoRect.left ?? videoRect.x) - (containerRect.left ?? containerRect.x),
      y: (videoRect.top ?? videoRect.y) - (containerRect.top ?? containerRect.y)
    }
  }

  /** Calculate the actual video content bounds, accounting for letterboxing/pillarboxing */
  protected getVideoContentBounds(): { x: number; y: number; width: number; height: number } {
    const rect = this.video.getBoundingClientRect()
    const videoWidth = this.video.videoWidth || rect.width
    const videoHeight = this.video.videoHeight || rect.height

    // Calculate aspect ratios
    const elementAspect = rect.width / rect.height
    const videoAspect = videoWidth / videoHeight

    let contentWidth: number
    let contentHeight: number
    let contentX: number
    let contentY: number

    if (Math.abs(elementAspect - videoAspect) < 0.01) {
      // Aspect ratios match - video fills the element
      contentWidth = rect.width
      contentHeight = rect.height
      contentX = 0
      contentY = 0
    } else if (elementAspect > videoAspect) {
      // Element is wider than video - pillarboxing (black bars on sides)
      contentHeight = rect.height
      contentWidth = rect.height * videoAspect
      contentX = (rect.width - contentWidth) / 2
      contentY = 0
    } else {
      // Element is taller than video - letterboxing (black bars top/bottom)
      contentWidth = rect.width
      contentHeight = rect.width / videoAspect
      contentX = 0
      contentY = (rect.height - contentHeight) / 2
    }

    return { x: contentX, y: contentY, width: contentWidth, height: contentHeight }
  }

  /** Update canvas size to match video content area. */
  protected updateCanvasSize(): void {
    if (!this.canvas) return

    const bounds = this.getVideoContentBounds()
    const width = bounds.width > 0 ? bounds.width : this.video.videoWidth || 1920
    const height = bounds.height > 0 ? bounds.height : this.video.videoHeight || 1080

    const pixelRatio = this.getDevicePixelRatio()
    const pixelWidth = Math.max(1, width * pixelRatio)
    const pixelHeight = Math.max(1, height * pixelRatio)
    this.canvasPixelWidth = pixelWidth
    this.canvasPixelHeight = pixelHeight

    // Position canvas to match video content area
    const mountOffset = this.getCanvasMountOffset()
    this.canvas.style.left = `${mountOffset.x + bounds.x}px`
    this.canvas.style.top = `${mountOffset.y + bounds.y}px`
    this.canvas.style.width = `${bounds.width}px`
    this.canvas.style.height = `${bounds.height}px`

    if (this.useWorkerOffscreen || this.pendingWorkerOffscreen || this.offscreenTransferPending) {
      const state = this.getWorkerRendererState()
      if (this.useWorkerOffscreen && state.sessionId && state.workerReady) {
        sendToWorker({
          type: 'resizeOffscreenCanvas',
          sessionId: state.sessionId,
          width: pixelWidth,
          height: pixelHeight
        }).catch(() => {})
      }
    } else {
      this.canvas.width = pixelWidth
      this.canvas.height = pixelHeight

      // Update GPU renderer size if active
      if (this.useWebGPU && this.webgpuRenderer) {
        this.webgpuRenderer.updateSize(pixelWidth, pixelHeight)
      } else if (this.useWebGL2 && this.webgl2Renderer) {
        this.webgl2Renderer.updateSize(pixelWidth, pixelHeight)
      }
    }

    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.invalidatePresentation()
    if (this.frameScheduler) {
      this.renderPausedFrame()
    }
  }

  protected abstract loadSubtitles(): Promise<void>
  protected abstract renderAtTime(time: number): SubtitleData | undefined
  protected abstract findCurrentIndex(time: number): number
  protected abstract renderAtIndex(index: number): SubtitleData | undefined
  protected abstract buildCueMetadata(index: number): SubtitleCueMetadata | null
  protected abstract getWorkerRendererState(): WorkerRendererState

  /** Check if a render is pending for the given index (async loading in progress) */
  protected abstract isPendingRender(index: number): boolean

  /** Start the render loop. */
  protected startRenderLoop(): void {
    if (!this.useWorkerOffscreen) {
      this.tempCanvas = document.createElement('canvas')
      this.tempCtx = this.tempCanvas.getContext('2d')
    }

    this.frameScheduler = new VideoFrameScheduler(this.video, this.frameAwareSync, (tick) =>
      this.renderSynchronizedFrame(tick)
    )
    this.renderPausedFrame()
    this.frameScheduler.start()
  }

  protected renderPausedFrame(): void {
    if (!this.video.paused && !this.video.ended) return
    this.renderSynchronizedFrame({ mediaTime: this.video.currentTime, presentedFrames: null })
  }

  /**
   * Render the cue for a media time synchronously, whether or not the video is paused.
   * Hosts call this from their own presented-frame callback so a cached cue paints on that frame.
   */
  renderAtMediaTime(mediaTime: number): void {
    this.renderSynchronizedFrame({ mediaTime, presentedFrames: null })
  }

  private renderSynchronizedFrame(tick: VideoFrameTick): void {
    if (this.disposed || !this.isLoaded) return

    const currentTime = tick.mediaTime + this.timeOffset
    this.lastSynchronizedTime = currentTime
    if (tick.presentedFrames !== null) {
      if (this.lastPresentedFrames !== null && tick.presentedFrames > this.lastPresentedFrames + 1) {
        this.perfStats.framesDropped += tick.presentedFrames - this.lastPresentedFrames - 1
      }
      this.lastPresentedFrames = tick.presentedFrames
    }

    const currentIndex = this.findCurrentIndex(currentTime)
    if (currentIndex === this.lastRenderedIndex) return

    const cacheHit =
      !this.useWorkerOffscreen && currentIndex >= 0 && this.getWorkerRendererState().frameCache.has(currentIndex)
    const workerOffscreenPresent = this.useWorkerOffscreen
    const startTime = performance.now()
    this.presentationToken++
    const outcome = this.renderFrame(currentTime, currentIndex)
    const endTime = performance.now()

    this.lastRenderedIndex = currentIndex
    this.lastRenderedTime = currentTime

    // Worker OffscreenCanvas presentation completes asynchronously. Its
    // callback records the real status, metadata, and render duration.
    if (workerOffscreenPresent) return

    const renderTime = endTime - startTime
    this.recordRenderPerformance(renderTime, endTime)

    if (outcome.warning) {
      this.emitWarning(outcome.warning)
    }

    const cue = currentIndex >= 0 ? this.buildCueMetadata(currentIndex) : null
    this.emitCueChange(cue)
    this.recordLastRenderInfo({
      time: currentTime,
      index: currentIndex,
      status: outcome.status,
      backend: this.currentRendererBackend,
      usingWorker: this.getCacheStats().usingWorker,
      cacheHit,
      renderDuration: Math.round(renderTime * 100) / 100,
      frameWidth: outcome.data?.width ?? null,
      frameHeight: outcome.data?.height ?? null,
      compositionCount: outcome.data?.compositionData.length ?? 0,
      cue,
      cache: this.getCacheStats(),
      capturedAt: endTime
    })
    this.emitEvent({ type: 'stats', stats: this.getStats() })
    if (currentIndex >= 0 && (this.prefetchBefore > 0 || this.prefetchAfter > 0)) {
      const prefetch = (this as unknown as { prefetchAroundTime?: (time: number) => Promise<void> }).prefetchAroundTime
      prefetch?.call(this, currentTime).catch(() => {})
    }
  }

  protected getCurrentSynchronizationTime(): number {
    return this.lastSynchronizedTime ?? this.video.currentTime + this.timeOffset
  }

  protected getPresentationToken(): number {
    return this.presentationToken
  }

  protected isCurrentPresentation(token: number): boolean {
    return !this.disposed && token === this.presentationToken
  }

  protected invalidatePresentation(): void {
    this.presentationToken++
  }

  protected watchPendingRender(index: number, pending: Promise<SubtitleData | null>): void {
    const token = this.getPresentationToken()
    void pending.then(
      () => {
        if (!this.isCurrentPresentation(token)) return
        if (this.findCurrentIndex(this.getCurrentSynchronizationTime()) !== index) return
        this.lastRenderedIndex = -1
        this.renderAtMediaTime(this.getCurrentSynchronizationTime() - this.timeOffset)
      },
      () => {}
    )
  }

  private recordRenderPerformance(renderTime: number, capturedAt: number, countAsDropped = true): void {
    this.perfStats.lastRenderTime = renderTime
    this.perfStats.renderTimes.push(renderTime)
    if (this.perfStats.renderTimes.length > 60) {
      this.perfStats.renderTimes.shift()
    }
    this.perfStats.framesRendered++
    this.perfStats.fpsTimestamps.push(capturedAt)
    if (countAsDropped && renderTime > 16.67) {
      this.perfStats.framesDropped++
    }
  }

  private recordOffscreenRenderCompletion(
    time: number,
    index: number,
    status: RenderFrameOutcome['status'],
    width: number | null,
    height: number | null,
    compositionCount: number,
    startedAt: number
  ): void {
    const completedAt = performance.now()
    const renderTime = completedAt - startedAt
    this.recordRenderPerformance(renderTime, completedAt, false)
    const cue = index >= 0 ? this.buildCueMetadata(index) : null
    this.emitCueChange(cue)
    this.recordLastRenderInfo({
      time,
      index,
      status,
      backend: this.currentRendererBackend,
      usingWorker: this.getCacheStats().usingWorker,
      cacheHit: false,
      renderDuration: Math.round(renderTime * 100) / 100,
      frameWidth: width,
      frameHeight: height,
      compositionCount,
      cue,
      cache: this.getCacheStats(),
      capturedAt: completedAt
    })
    this.emitEvent({ type: 'stats', stats: this.getStats() })
  }

  /** Render a subtitle frame to the canvas. */
  protected renderFrame(time: number, index: number): RenderFrameOutcome {
    if (!this.canvas) {
      return { status: 'failed', data: null, warning: null }
    }

    if (this.useWorkerOffscreen) {
      return this.renderFrameWorkerOffscreen(time, index)
    }

    // Get the data for this index
    const data = index >= 0 ? this.renderAtIndex(index) : undefined

    // If data is undefined, it means async loading is in progress
    // Keep showing the last frame only while waiting for async data
    // Note: null means "loaded but empty" (clear screen), undefined means "still loading"
    let stalePending = false
    if (data === undefined && this.lastRenderedData !== null && index >= 0) {
      // Check if this index has a pending render (truly async loading)
      // If not pending, it means the render returned no data immediately
      if (this.isPendingRender(index)) {
        if (!this.clearStaleWhilePending) {
          // Don't clear - keep showing the last frame while loading
          return { status: 'pending', data: null, warning: null }
        }
        // The previous cue has ended: clear it below instead of holding it
        stalePending = true
      }
    }

    const renderIssue = index >= 0 ? (this.getWorkerRendererState().renderIssues.get(index) ?? null) : null
    const warning = warningFromRenderIssue(renderIssue, { format: this.format, cueIndex: index })

    // Use best available renderer
    if (this.useWebGPU && this.webgpuRenderer) {
      this.renderFrameWebGPU(data, index)
    } else if (this.useWebGL2 && this.webgl2Renderer) {
      this.renderFrameWebGL2(data, index)
    } else {
      this.renderFrameCanvas2D(data, index)
    }

    if (index < 0) {
      return { status: 'cleared', data: null, warning: null }
    }

    if (stalePending) {
      return { status: 'pending', data: null, warning: null }
    }

    if (warning) {
      return { status: 'failed', data: data ?? null, warning }
    }

    if (!data || data.compositionData.length === 0) {
      return { status: 'empty', data: data ?? null, warning: null }
    }

    return { status: 'rendered', data, warning: null }
  }

  /** Optional async preparation hook before presenting a cue via Worker OffscreenCanvas. */
  protected prepareCueForOffscreen(_index: number): Promise<void> | null {
    return null
  }

  /** Optional hook when Worker OffscreenCanvas reports a missing or truncated sparse byte range. */
  protected handleOffscreenRangeMiss(_index: number, _issue: string): Promise<boolean> | null {
    return null
  }

  private renderFrameWorkerOffscreen(time: number, index: number): RenderFrameOutcome {
    const state = this.getWorkerRendererState()
    if (!state.sessionId || !state.workerReady) {
      queueMicrotask(() => this.fallbackFromWorkerOffscreen('Worker session is not ready.'))
      return { status: 'pending', data: null, warning: null }
    }

    const token = this.getPresentationToken()
    const sessionId = state.sessionId
    const startedAt = performance.now()
    const prepPromise = index >= 0 ? this.prepareCueForOffscreen(index) : null

    const runPresent = () =>
      sendToWorker({
        type: 'presentOffscreen',
        sessionId,
        format: this.format,
        index,
        canvasWidth: this.canvasPixelWidth,
        canvasHeight: this.canvasPixelHeight,
        displaySettings: { ...this.displaySettings }
      })

    void (
      prepPromise ? prepPromise.then(() => (this.isCurrentPresentation(token) ? runPresent() : null)) : runPresent()
    )
      .then((response) => {
        if (!response || !this.isCurrentPresentation(token)) return
        if (response.type === 'error') {
          this.recordOffscreenRenderCompletion(time, index, 'failed', null, null, 0, startedAt)
          this.fallbackFromWorkerOffscreen(response.message)
          return
        }
        if (response.type !== 'offscreenPresented') {
          this.recordOffscreenRenderCompletion(time, index, 'failed', null, null, 0, startedAt)
          this.fallbackFromWorkerOffscreen(`Unexpected worker response: ${response.type}`)
          return
        }
        if (response.status === 'failed') {
          const rawIssue = response.renderIssue?.trim() || ''
          if (index >= 0 && (rawIssue === 'RANGE_MISSING' || rawIssue === 'RANGE_TRUNCATED')) {
            const recovery = this.handleOffscreenRangeMiss(index, rawIssue)
            if (recovery) {
              void recovery.then((recovered) => {
                if (!recovered || !this.isCurrentPresentation(token)) return
                this.lastRenderedIndex = -1
                this.renderAtMediaTime(this.getCurrentSynchronizationTime() - this.timeOffset)
              })
              return
            }
          }
          const warning = warningFromRenderIssue(rawIssue || null, {
            format: this.format,
            cueIndex: index
          })
          if (warning) {
            this.emitWarning(warning)
          }
          this.recordOffscreenRenderCompletion(
            time,
            index,
            'failed',
            response.width ?? null,
            response.height ?? null,
            response.compositionCount ?? 0,
            startedAt
          )
          if (response.fatal) {
            this.fallbackFromWorkerOffscreen(response.renderIssue || 'Offscreen presentation failed.')
          }
          return
        }

        if (response.status === 'cleared' || response.status === 'empty' || response.compositionCount === 0) {
          this.lastRenderedData = null
        }

        if (index >= 0) {
          this.offscreenFrameMetadata.set(index, {
            width: response.width ?? null,
            height: response.height ?? null,
            bounds: response.bounds ?? null,
            compositionCount: response.compositionCount ?? 0
          })
        }

        const warning = warningFromRenderIssue(response.renderIssue?.trim() || null, {
          format: this.format,
          cueIndex: index
        })
        if (warning) {
          this.emitWarning(warning)
        }

        this.recordOffscreenRenderCompletion(
          time,
          index,
          response.status,
          response.width ?? null,
          response.height ?? null,
          response.compositionCount ?? 0,
          startedAt
        )
      })
      .catch((error) => {
        if (!this.isCurrentPresentation(token)) return
        this.recordOffscreenRenderCompletion(time, index, 'failed', null, null, 0, startedAt)
        this.fallbackFromWorkerOffscreen(error instanceof Error ? error.message : String(error))
      })

    if (index < 0) {
      this.lastRenderedData = null
      return { status: 'cleared', data: null, warning: null }
    }

    return { status: 'pending', data: null, warning: null }
  }

  protected computeLayout(data: SubtitleData): SubtitleRenderLayout {
    if (!this.canvas) {
      return { scaleX: 1, scaleY: 1, shiftX: 0, shiftY: 0, opacity: this.displaySettings.opacity }
    }

    const safeDataWidth = data.width > 0 ? data.width : this.canvas.width
    const safeDataHeight = data.height > 0 ? data.height : this.canvas.height
    const stretchScaleX = this.canvas.width / safeDataWidth
    const stretchScaleY = this.canvas.height / safeDataHeight
    const bounds =
      getSubtitleBounds(data) ??
      ({
        x: 0,
        y: 0,
        width: safeDataWidth,
        height: safeDataHeight
      } as const)
    const { scale, aspectMode, verticalOffset, horizontalOffset, horizontalAlign, bottomPadding, safeArea, opacity } =
      this.displaySettings

    let baseScaleX = stretchScaleX
    let baseScaleY = stretchScaleY
    let frameShiftX = 0
    let frameShiftY = 0

    if (aspectMode !== 'stretch') {
      const uniformScale =
        aspectMode === 'cover' ? Math.max(stretchScaleX, stretchScaleY) : Math.min(stretchScaleX, stretchScaleY)

      baseScaleX = uniformScale
      baseScaleY = uniformScale
      frameShiftX = (this.canvas.width - safeDataWidth * uniformScale) / 2
      frameShiftY = (this.canvas.height - safeDataHeight * uniformScale) / 2
    }

    const anchorX =
      horizontalAlign === 'left'
        ? bounds.x
        : horizontalAlign === 'right'
          ? bounds.x + bounds.width
          : bounds.x + bounds.width / 2
    const anchorY = bounds.y + bounds.height

    const scaleX = baseScaleX * scale
    const scaleY = baseScaleY * scale
    const anchorShiftX = frameShiftX + anchorX * baseScaleX * (1 - scale)
    const anchorShiftY = frameShiftY + anchorY * baseScaleY * (1 - scale)

    let shiftX = anchorShiftX + (horizontalOffset / 100) * this.canvas.width
    let shiftY = anchorShiftY + (verticalOffset / 100) * this.canvas.height
    shiftY -= (bottomPadding / 100) * this.canvas.height

    const safeX = (safeArea / 100) * this.canvas.width
    const safeY = (safeArea / 100) * this.canvas.height
    const finalMinX = bounds.x * scaleX + shiftX
    const finalMinY = bounds.y * scaleY + shiftY
    const finalMaxX = (bounds.x + bounds.width) * scaleX + shiftX
    const finalMaxY = (bounds.y + bounds.height) * scaleY + shiftY

    if (finalMinX < safeX) shiftX += safeX - finalMinX
    if (finalMaxX > this.canvas.width - safeX) shiftX -= finalMaxX - (this.canvas.width - safeX)
    if (finalMinY < safeY) shiftY += safeY - finalMinY
    if (finalMaxY > this.canvas.height - safeY) shiftY -= finalMaxY - (this.canvas.height - safeY)

    return {
      scaleX,
      scaleY,
      shiftX,
      shiftY,
      opacity
    }
  }

  /** Render using WebGPU. */
  private renderFrameWebGPU(data: SubtitleData | undefined, index: number): void {
    if (!this.webgpuRenderer || !this.canvas) return

    // If no subtitle at this index, clear
    if (index < 0 || !data || data.compositionData.length === 0) {
      this.webgpuRenderer.clear()
      this.lastRenderedData = null
      return
    }

    // Store for potential reuse
    this.lastRenderedData = data

    // Calculate base scale factors
    const layout = this.computeLayout(data)

    this.webgpuRenderer.render(
      data.compositionData,
      data.width,
      data.height,
      layout.scaleX,
      layout.scaleY,
      layout.shiftX,
      layout.shiftY,
      layout.opacity
    )
  }

  /** Render using WebGL2. */
  private renderFrameWebGL2(data: SubtitleData | undefined, index: number): void {
    if (!this.webgl2Renderer || !this.canvas) return

    if (index < 0 || !data || data.compositionData.length === 0) {
      this.webgl2Renderer.clear()
      this.lastRenderedData = null
      return
    }

    this.lastRenderedData = data

    const layout = this.computeLayout(data)

    this.webgl2Renderer.render(
      data.compositionData,
      data.width,
      data.height,
      layout.scaleX,
      layout.scaleY,
      layout.shiftX,
      layout.shiftY,
      layout.opacity
    )
  }

  /** Render using Canvas2D. */
  private renderFrameCanvas2D(data: SubtitleData | undefined, index: number): void {
    if (!this.ctx || !this.canvas) return

    // Clear canvas
    this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height)

    // If no subtitle at this index, we're done
    if (index < 0 || !data || data.compositionData.length === 0) {
      this.lastRenderedData = null
      return
    }

    // Store for potential reuse
    this.lastRenderedData = data

    const layout = this.computeLayout(data)

    this.ctx.save()
    this.ctx.globalAlpha = layout.opacity

    for (const comp of data.compositionData) {
      if (!this.tempCanvas || !this.tempCtx) continue

      // Resize temp canvas if needed
      if (this.tempCanvas.width !== comp.pixelData.width || this.tempCanvas.height !== comp.pixelData.height) {
        this.tempCanvas.width = comp.pixelData.width
        this.tempCanvas.height = comp.pixelData.height
      }

      this.tempCtx.putImageData(comp.pixelData, 0, 0)

      // Calculate position with scale and offset applied
      // Center the scaled content horizontally
      const scaledWidth = comp.pixelData.width * layout.scaleX
      const scaledHeight = comp.pixelData.height * layout.scaleY
      const adjustedX = comp.x * layout.scaleX + layout.shiftX
      const adjustedY = comp.y * layout.scaleY + layout.shiftY

      this.ctx.drawImage(this.tempCanvas, adjustedX, adjustedY, scaledWidth, scaledHeight)
    }

    this.ctx.restore()
  }

  /** Dispose of all resources. */
  dispose(): void {
    this.disposed = true
    this.lifecycle.abort()
    this.invalidatePresentation()

    this.frameScheduler?.stop()
    this.frameScheduler = null

    this.resizeObserver?.disconnect()
    this.resizeObserver = null
    if (this.windowResizeHandler) {
      window.removeEventListener('resize', this.windowResizeHandler)
      this.windowResizeHandler = null
    }
    if (this.loadedMetadataHandler) {
      this.video.removeEventListener('loadedmetadata', this.loadedMetadataHandler)
      this.video.removeEventListener('resize', this.loadedMetadataHandler)
      this.loadedMetadataHandler = null
    }
    if (this.seekedHandler) {
      this.video.removeEventListener('seeked', this.seekedHandler)
      this.seekedHandler = null
    }

    // Clean up GPU renderers
    if (this.webgpuRenderer) {
      this.webgpuRenderer.destroy()
      this.webgpuRenderer = null
    }
    if (this.webgl2Renderer) {
      this.webgl2Renderer.destroy()
      this.webgl2Renderer = null
    }

    const state = this.getWorkerRendererState()
    if (this.useWorkerOffscreen && state.sessionId) {
      sendToWorker({ type: 'detachOffscreenCanvas', sessionId: state.sessionId }).catch(() => {})
    }

    this.removeOwnedCanvas()
    this.canvas = null
    this.ctx = null
    this.tempCanvas = null
    this.tempCtx = null
    this.lastRenderedData = null
    this.currentCueMetadata = null
    this.parserMetadata = null
    this.lastRenderInfo = null
    this.offscreenFrameMetadata.clear()
    this.useWebGPU = false
    this.useWebGL2 = false
    this.useWorkerOffscreen = false
    this.pendingWorkerOffscreen = false
    this.offscreenTransferPending = false
    this.offscreenAttachPromise = null
  }
}

/**
 * High-level PGS subtitle renderer with Web Worker support.
 * Compatible with the old libpgs-js API.
 */
export class PgsRenderer extends BaseVideoSubtitleRenderer implements LiveSubtitleRenderer {
  private pgsParser: PgsParser | null = null
  private state = createWorkerState()
  private streamOperationQueue: Promise<void> = Promise.resolve()
  private streamGeneration = 0
  private onLoading?: () => void
  private onLoaded?: () => void
  private onError?: (error: Error) => void

  constructor(options: VideoSubtitleOptions) {
    super(options, 'pgs')
    this.onLoading = options.onLoading
    this.onLoaded = options.onLoaded
    this.onError = options.onError
    applyCacheLimit(this.state, this.cacheLimit)
    this.startInit()
  }

  protected async loadSubtitles(): Promise<void> {
    try {
      this.emitEvent({ type: 'loading', format: 'pgs' })
      this.onLoading?.()

      if (this.subContent) {
        const data = new Uint8Array(this.subContent)
        this.emitLoadProgress('pgs', this.memoryProgress(data.byteLength), 0)
        await this.loadPgsBuffer(data, true)
        this.onLoaded?.()
        return
      }

      if (!this.subUrl) {
        await this.beginPgsPushSession()
        this.onLoaded?.()
        return
      }

      if (!this.streamingLoad) {
        const { data, strategy, rangeSupported, total } = await fetchSubtitleAsset(
          this.subUrl,
          this.fetchOptions(this.rangeRequests, (progress) =>
            this.emitLoadProgress('pgs', progress, this.state.timestamps.length)
          )
        )
        this.emitLoadProgress(
          'pgs',
          { loaded: data.byteLength, total: total ?? data.byteLength, ratio: 1, rangeSupported, strategy },
          0
        )
        await this.loadPgsBuffer(data, false)
        this.onLoaded?.()
        return
      }

      await this.loadPgsStreaming(this.subUrl)
      this.onLoaded?.()
    } catch (error) {
      if (this.disposed) return
      const resolvedError = normalizeSubtitleError(error, { format: 'pgs' })
      this.emitEvent({ type: 'error', format: 'pgs', error: resolvedError })
      this.onError?.(resolvedError)
    }
  }

  /** Resolve an append response, which may carry only new timestamps, to the full list. */
  private mergePgsTimestamps(response: { timestamps: Float64Array; timestampBase?: number }): Float64Array {
    if (response.timestampBase === undefined) return response.timestamps
    return spliceTimestamps(this.state.timestamps, response.timestampBase, response.timestamps)
  }

  private applyPgsIndexState(
    metadata: SubtitleParserMetadata,
    timestamps: Float64Array,
    partial: boolean,
    usingWorker: boolean
  ): void {
    this.state.metadata = metadata
    this.state.timestamps = timestamps
    this.setParserMetadata(metadata)
    this.emitIndexed('pgs', metadata, partial)
    if (!this.isLoaded && timestamps.length > 0) {
      this.isLoaded = true
      if (usingWorker) {
        this.state.workerReady = true
        this.emitWorkerState(true, true, this.state.sessionId)
      }
    }
  }

  private async beginPgsPushSession(): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const response = await sendToWorker({ type: 'beginPgs', sessionId: this.state.sessionId })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'pgsProgress') throw new Error('Unexpected PGS worker response')

        this.applyPgsIndexState(response.metadata, response.timestamps, true, true)
        this.state.workerReady = true
        this.isLoaded = true
        this.emitWorkerState(true, true, this.state.sessionId)
        return
      } catch (workerError) {
        this.state.useWorker = false
        this.releaseWorkerSession(this.state)
        this.state.sessionId = null
        this.emitWorkerState(false, false, null, true)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'PGS worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'pgs',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    await this.yieldToMain()
    this.pgsParser = new PgsParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
    this.pgsParser.reset()
    const metadata = this.pgsParser.getMetadata()
    this.applyPgsIndexState(metadata, this.pgsParser.getTimestamps(), true, false)
    this.isLoaded = true
  }

  private enqueueStreamOperation<T>(operation: () => Promise<T>): Promise<T> {
    const run = async (): Promise<T> => {
      try {
        await this.waitUntilInitialized()
        return await operation()
      } catch (error) {
        const resolvedError = normalizeSubtitleError(error, { format: 'pgs' })
        this.emitEvent({ type: 'error', format: 'pgs', error: resolvedError })
        this.onError?.(resolvedError)
        throw resolvedError
      }
    }
    const result = this.streamOperationQueue.then(run, run)
    this.streamOperationQueue = result.then(
      () => undefined,
      () => undefined
    )
    return result
  }

  /** Append a chunk to the active PGS stream and return the number of newly indexed cues. */
  append(data: SubtitleStreamChunk): Promise<number> {
    return this.enqueueStreamOperation(async () => {
      const chunk = data instanceof Uint8Array ? data : new Uint8Array(data)
      if (chunk.byteLength === 0) return 0

      let added: number
      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const response = await sendToWorker({
          type: 'appendPgs',
          sessionId: this.state.sessionId,
          data: createTransferableBuffer(chunk, true)
        })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'pgsProgress') throw new Error('Unexpected PGS worker response')
        added = response.added
        const timestamps = this.mergePgsTimestamps(response)
        if (added > 0) {
          this.applyPgsIndexState(response.metadata, timestamps, true, true)
        } else {
          this.state.metadata = response.metadata
          this.state.timestamps = timestamps
        }
      } else {
        if (!this.pgsParser) throw new Error('PGS parser is not initialized')
        added = this.pgsParser.feed(chunk)
        if (added > 0) {
          this.applyPgsIndexState(this.pgsParser.getMetadata(), this.pgsParser.getTimestamps(), true, false)
        }
      }

      if (added > 0) this.refreshStreamPresentation()
      return added
    })
  }

  /** Flush incomplete trailing PGS input and return the total indexed cue count. */
  flush(): Promise<number> {
    return this.enqueueStreamOperation(async () => {
      let count: number
      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const response = await sendToWorker({ type: 'finishPgs', sessionId: this.state.sessionId })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'pgsProgress') throw new Error('Unexpected PGS worker response')
        count = response.count
        this.applyPgsIndexState(response.metadata, response.timestamps, false, true)
      } else {
        if (!this.pgsParser) throw new Error('PGS parser is not initialized')
        count = this.pgsParser.finishFeed()
        this.applyPgsIndexState(this.pgsParser.getMetadata(), this.pgsParser.getTimestamps(), false, false)
      }

      this.refreshStreamPresentation()
      return count
    })
  }

  /** Reset the PGS stream while keeping the renderer and canvas ready for more chunks. */
  reset(): Promise<void> {
    return this.enqueueStreamOperation(async () => {
      this.streamGeneration++
      try {
        if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
          const response = await sendToWorker({ type: 'resetPgs', sessionId: this.state.sessionId })
          if (response.type === 'error') throw new Error(response.message)
          if (response.type !== 'pgsProgress') throw new Error('Unexpected PGS worker response')
          this.applyPgsIndexState(response.metadata, response.timestamps, true, true)
        } else {
          if (!this.pgsParser) throw new Error('PGS parser is not initialized')
          this.pgsParser.reset()
          this.applyPgsIndexState(this.pgsParser.getMetadata(), this.pgsParser.getTimestamps(), true, false)
        }

        this.state.frameCache.clear()
        this.state.renderIssues.clear()
        this.state.pendingRenders.clear()
        this.clearStreamPresentation()
        this.emitCacheChange(0, 0)
      } finally {
        this.streamGeneration++
      }
    })
  }

  private async loadPgsBuffer(data: Uint8Array, preserveSource: boolean): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const transferableData = createTransferableBuffer(data, preserveSource)
        const loadResponse = await sendToWorker({
          type: 'loadPgs',
          sessionId: this.state.sessionId,
          data: transferableData
        })

        if (loadResponse.type === 'pgsLoaded') {
          this.state.workerReady = true
          this.state.metadata = loadResponse.metadata
          this.state.timestamps = loadResponse.timestamps
          this.isLoaded = true
          this.setParserMetadata(loadResponse.metadata)
          this.emitIndexed('pgs', loadResponse.metadata, false)
          this.emitWorkerState(true, true, this.state.sessionId)
          return
        } else if (loadResponse.type === 'error') {
          throw new Error(loadResponse.message)
        }
      } catch (workerError) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'PGS worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'pgs',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    await this.loadOnMainThread(data)
  }

  private async loadPgsStreaming(url: string): Promise<void> {
    let usedWorker = false
    let indexedOnce = false

    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const begin = await sendToWorker({ type: 'beginPgs', sessionId: this.state.sessionId })
        if (begin.type === 'error') throw new Error(begin.message)
        usedWorker = true
      } catch (workerError) {
        this.state.useWorker = false
        usedWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'PGS worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'pgs',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    if (!usedWorker) {
      await this.yieldToMain()
      this.pgsParser = new PgsParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
      this.pgsParser.reset()
    }

    try {
      const { data, strategy, rangeSupported, total } = await fetchSubtitleAsset(
        url,
        this.fetchOptions(this.rangeRequests, (progress) =>
          this.emitLoadProgress('pgs', progress, this.state.timestamps.length)
        ),
        async (chunk, progress) => {
          if (chunk.byteLength === 0) return

          if (usedWorker && this.state.sessionId) {
            const transferable = createTransferableBuffer(chunk, true)
            const response = await sendToWorker({
              type: 'appendPgs',
              sessionId: this.state.sessionId,
              data: transferable
            })
            if (response.type === 'pgsProgress') {
              const timestamps = this.mergePgsTimestamps(response)
              if (response.added > 0 || !indexedOnce) {
                this.applyPgsIndexState(response.metadata, timestamps, true, true)
                indexedOnce = true
              } else {
                this.state.timestamps = timestamps
                this.state.metadata = response.metadata
              }
            } else if (response.type === 'error') {
              throw new Error(response.message)
            }
          } else if (this.pgsParser) {
            const added = this.pgsParser.feed(chunk)
            if (added > 0 || !indexedOnce) {
              const metadata = this.pgsParser.getMetadata()
              this.applyPgsIndexState(metadata, this.pgsParser.getTimestamps(), true, false)
              indexedOnce = true
            }
          }

          this.emitLoadProgress('pgs', progress, this.state.timestamps.length)
        }
      )

      if (usedWorker && this.state.sessionId) {
        const finish = await sendToWorker({ type: 'finishPgs', sessionId: this.state.sessionId })
        if (finish.type === 'pgsProgress') {
          this.applyPgsIndexState(finish.metadata, finish.timestamps, false, true)
          this.state.workerReady = true
          this.isLoaded = true
          this.emitWorkerState(true, true, this.state.sessionId)
        } else if (finish.type === 'error') {
          throw new Error(finish.message)
        }
      } else if (this.pgsParser) {
        this.pgsParser.finishFeed()
        const metadata = this.pgsParser.getMetadata()
        this.state.timestamps = this.pgsParser.getTimestamps()
        this.state.metadata = metadata
        this.isLoaded = true
        this.setParserMetadata(metadata)
        this.emitIndexed('pgs', metadata, false)
        if (metadata.cueCount === 0) {
          this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
        }
      }

      this.emitLoadProgress(
        'pgs',
        {
          loaded: data.byteLength,
          total: total ?? data.byteLength,
          ratio: 1,
          rangeSupported,
          strategy: strategy as AssetFetchStrategy
        },
        this.state.timestamps.length
      )
    } catch (error) {
      if (usedWorker) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
      }
      if (this.disposed) throw error
      this.emitWarning(
        createSubtitleWarning('RANGE_FALLBACK', 'Progressive PGS load failed; retrying with a full buffer fetch.', {
          format: 'pgs',
          details: { reason: error instanceof Error ? error.message : String(error) }
        })
      )
      const { data } = await fetchSubtitleAsset(url, this.fetchOptions(this.rangeRequests))
      await this.loadPgsBuffer(data, false)
    }
  }

  private async loadOnMainThread(data: Uint8Array): Promise<void> {
    await this.yieldToMain()

    this.pgsParser = new PgsParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })

    await new Promise<void>((resolve) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        const count = this.pgsParser!.load(data)
        this.state.timestamps = this.pgsParser!.getTimestamps()
        this.state.metadata = this.pgsParser!.getMetadata()
        this.isLoaded = true
        this.setParserMetadata(this.state.metadata)
        this.emitIndexed('pgs', this.state.metadata, false)
        if (count === 0) {
          this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
        }
        resolve()
      })
    })
  }

  protected getWorkerRendererState(): WorkerRendererState {
    return this.state
  }

  /** Yield to main thread to prevent UI blocking */
  private yieldToMain(): Promise<void> {
    // Use scheduler.yield if available (Chrome 115+)
    const globalScheduler = (globalThis as unknown as { scheduler?: { yield?: () => Promise<void> } }).scheduler
    if (globalScheduler && typeof globalScheduler.yield === 'function') {
      return globalScheduler.yield()
    }
    // Fallback to setTimeout
    return new Promise((resolve) => setTimeout(resolve, 0))
  }

  protected renderAtTime(time: number): SubtitleData | undefined {
    const index = this.findCurrentIndex(time)
    return index < 0 ? undefined : this.renderAtIndex(index)
  }

  protected findCurrentIndex(time: number): number {
    if (this.state.useWorker && this.state.workerReady) {
      return binarySearchTimestamp(this.state.timestamps, time * 1000)
    }
    return this.pgsParser?.findIndexAtTimestamp(time) ?? -1
  }

  protected renderAtIndex(index: number): SubtitleData | undefined {
    if (this.state.frameCache.has(index)) {
      return this.state.frameCache.get(index) ?? undefined
    }

    if (this.state.useWorker && this.state.workerReady) {
      if (!this.state.pendingRenders.has(index)) {
        const generation = this.streamGeneration
        const renderTask = sendToWorker({
          type: 'renderPgsAtIndex',
          sessionId: this.state.sessionId!,
          index
        }).then((response) => {
          if (response.type === 'pgsFrame') {
            return {
              frame: response.frame ? convertFrameData(response.frame) : null,
              renderIssue: response.renderIssue?.trim() || null
            }
          }

          return { frame: null, renderIssue: null }
        })

        const renderPromise = renderTask.then(({ frame }) => frame)

        this.state.pendingRenders.set(index, renderPromise)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        renderTask.then(({ frame, renderIssue }) => {
          if (generation !== this.streamGeneration || this.disposed) return
          setCachedFrame(this.state, index, frame, renderIssue)
          this.state.pendingRenders.delete(index)
          this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        })
      }
      this.watchPendingRender(index, this.state.pendingRenders.get(index)!)
      // Return undefined to indicate async loading in progress
      return undefined
    }

    const rendered = this.pgsParser?.renderAtIndex(index) ?? null
    setCachedFrame(this.state, index, rendered, this.pgsParser?.getLastRenderIssue() ?? null)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ?? undefined
  }

  protected buildCueMetadata(index: number): SubtitleCueMetadata | null {
    if (this.pgsParser) {
      return this.pgsParser.getCueMetadata(index)
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.state.timestamps[index + 1] ?? startTime + 5000
    const frame = this.state.frameCache.get(index) ?? null
    const offscreenFrame = this.getOffscreenFrameMetadata(index)

    return {
      index,
      format: 'pgs',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: metadata.screenWidth,
      screenHeight: metadata.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : (offscreenFrame?.bounds ?? null),
      compositionCount: frame?.compositionData.length ?? offscreenFrame?.compositionCount ?? 0
    }
  }

  protected isPendingRender(index: number): boolean {
    return this.state.pendingRenders.has(index)
  }

  protected onSeek(): void {
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearPgsCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.pgsParser?.clearCache()
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearPgsCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.pgsParser?.clearCache()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  async prefetchRange(startIndex: number, endIndex: number): Promise<void> {
    const safeStart = Math.max(0, Math.min(startIndex, endIndex))
    const safeEnd = Math.min(Math.max(startIndex, endIndex), this.state.timestamps.length - 1)

    for (let index = safeStart; index <= safeEnd; index++) {
      if (this.state.frameCache.has(index)) continue
      const result = this.renderAtIndex(index)
      if (result === undefined && this.state.pendingRenders.has(index)) {
        await this.state.pendingRenders.get(index)
      }
    }
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    await this.prefetchRange(currentIndex - before, currentIndex + after)
  }

  /** Get performance statistics for PGS renderer */
  getStats(): SubtitleRendererStats {
    const baseStats = this.getBaseStats()
    return {
      ...baseStats,
      usingWorker: this.state.useWorker && this.state.workerReady,
      cachedFrames: this.state.frameCache.size,
      pendingRenders: this.state.pendingRenders.size,
      totalEntries: this.state.timestamps.length || (this.pgsParser?.getTimestamps().length ?? 0)
    }
  }

  dispose(): void {
    this.streamGeneration++
    super.dispose()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.releaseWorkerSession(this.state)
    this.pgsParser?.dispose()
    this.pgsParser = null
  }
}

/**
 * High-level VobSub subtitle renderer with Web Worker support.
 * Compatible with the old libpgs-js API.
 */
export class VobSubRenderer extends BaseVideoSubtitleRenderer {
  private vobsubParser: VobSubParserLowLevel | null = null
  private idxUrl?: string
  private idxContent?: string
  private fileName?: string
  private state = createWorkerState()
  private onLoading?: () => void
  private onLoaded?: () => void
  private onError?: (error: Error) => void

  // Cue end times (ms) for the main-thread index lookup in worker mode; starts live in state.timestamps
  private cueEnds: Float64Array | null = null

  // IDX-guided on-demand HTTP Range loading state
  private onDemandActive = false
  private onDemandTotalBytes = 0
  private onDemandEtag: string | null = null
  private onDemandFilePositions: Float64Array | null = null
  private onDemandFetchedRanges: Array<{ start: number; end: number }> = []
  private onDemandInFlight: Array<{ start: number; end: number; promise: Promise<void> }> = []
  private onDemandFallbackPromise: Promise<void> | null = null
  private onDemandIdxData: string | null = null
  private onDemandBytesFetched = 0

  constructor(options: VideoVobSubOptions) {
    super(options, 'vobsub')
    this.idxUrl =
      options.idxUrl ||
      (options.subUrl && /\.sub$/i.test(options.subUrl) ? options.subUrl.replace(/\.sub$/i, '.idx') : undefined)
    this.idxContent = options.idxContent
    this.fileName = options.fileName
    this.onLoading = options.onLoading
    this.onLoaded = options.onLoaded
    this.onError = options.onError
    this.clearStaleWhilePending = true
    applyCacheLimit(this.state, this.cacheLimit)
    this.startInit()
  }

  protected async loadSubtitles(): Promise<void> {
    try {
      this.emitEvent({ type: 'loading', format: 'vobsub' })
      this.onLoading?.()

      const useMksSource =
        !this.idxContent &&
        !this.idxUrl &&
        isMksSource({
          subData: this.subContent,
          fileName: this.fileName,
          subUrl: this.subUrl
        })

      if (this.subContent && (useMksSource || this.idxContent)) {
        const subData = new Uint8Array(this.subContent)
        this.emitLoadProgress('vobsub', this.memoryProgress(subData.byteLength), 0)
        await this.loadVobSubBuffer(subData, this.idxContent, useMksSource, true)
        this.onLoaded?.()
        return
      }

      if (useMksSource) {
        await this.loadVobSubMksStreaming()
        this.onLoaded?.()
        return
      }

      await this.loadVobSubIdxSubStreaming()
      this.onLoaded?.()
    } catch (error) {
      if (this.disposed) return
      const resolvedError = normalizeSubtitleError(error, { format: 'vobsub' })
      this.emitEvent({ type: 'error', format: 'vobsub', error: resolvedError })
      this.onError?.(resolvedError)
    }
  }

  private applyVobSubIndexState(
    metadata: SubtitleParserMetadata,
    timestamps: Float64Array,
    partial: boolean,
    renderable: boolean,
    usingWorker: boolean
  ): void {
    this.state.metadata = metadata
    this.state.timestamps = timestamps
    this.setParserMetadata(metadata)
    this.emitIndexed('vobsub', metadata, partial)
    if (renderable && !this.isLoaded && timestamps.length > 0) {
      this.isLoaded = true
      if (usingWorker) {
        this.state.workerReady = true
        this.emitWorkerState(true, true, this.state.sessionId)
      }
    }
  }

  private async ensureVobSubWorkerSession(): Promise<boolean> {
    if (!this.state.useWorker) return false
    try {
      this.state.sessionId = createWorkerSessionId()
      await getOrCreateWorker()
      this.emitWorkerState(true, false, this.state.sessionId)
      return true
    } catch (workerError) {
      this.state.useWorker = false
      this.emitWorkerState(false, false, this.state.sessionId, true)
      this.releaseWorkerSession(this.state)
      this.emitWarning(
        createSubtitleWarning(
          'WORKER_FALLBACK',
          'VobSub worker initialization failed, falling back to main-thread rendering.',
          {
            format: 'vobsub',
            details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
          }
        )
      )
      return false
    }
  }

  private async loadVobSubBuffer(
    subData: Uint8Array,
    idxData: string | undefined,
    useMksSource: boolean,
    preserveSource: boolean
  ): Promise<void> {
    if (await this.ensureVobSubWorkerSession()) {
      try {
        const transferableSubData = createTransferableBuffer(subData, preserveSource)
        const loadResponse = await sendToWorker(
          useMksSource
            ? {
                type: 'loadVobSubMks',
                sessionId: this.state.sessionId!,
                subData: transferableSubData
              }
            : {
                type: 'loadVobSub',
                sessionId: this.state.sessionId!,
                idxContent: idxData!,
                subData: transferableSubData
              }
        )

        if (loadResponse.type === 'vobSubLoaded') {
          if (!useMksSource && idxData && loadResponse.count === 0) {
            throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
              format: 'vobsub'
            })
          }
          this.state.workerReady = true
          this.state.metadata = loadResponse.metadata
          this.state.timestamps = loadResponse.timestamps
          await this.loadCueTable()
          this.isLoaded = true
          this.setParserMetadata(loadResponse.metadata)
          this.emitIndexed('vobsub', loadResponse.metadata, false)
          this.emitWorkerState(true, true, this.state.sessionId)
          return
        } else if (loadResponse.type === 'error') {
          throw new Error(loadResponse.message)
        }
      } catch (workerError) {
        if (workerError instanceof SubtitleDiagnosticError && workerError.code === 'BAD_IDX') {
          throw workerError
        }
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'VobSub worker load failed, falling back to main-thread rendering.',
            {
              format: 'vobsub',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    await this.loadOnMainThread(subData, idxData, useMksSource)
  }

  private async loadVobSubMksStreaming(): Promise<void> {
    if (this.subContent) {
      await this.loadVobSubBuffer(new Uint8Array(this.subContent), undefined, true, true)
      return
    }
    if (!this.subUrl) {
      throw createSubtitleDiagnosticError('MISSING_INPUT', 'No SUB content or URL provided.', { format: 'vobsub' })
    }

    const { data, strategy, rangeSupported, total } = await fetchSubtitleAsset(
      this.subUrl,
      this.fetchOptions(this.rangeRequests && this.streamingLoad, (progress) =>
        this.emitLoadProgress('vobsub', progress, this.state.timestamps.length)
      )
    )
    this.emitLoadProgress(
      'vobsub',
      {
        loaded: data.byteLength,
        total: total ?? data.byteLength,
        ratio: 1,
        rangeSupported,
        strategy
      },
      0
    )
    await this.loadVobSubBuffer(data, undefined, true, false)
  }

  private async loadVobSubIdxSubStreaming(): Promise<void> {
    const canProbeRange = Boolean(!this.subContent && this.subUrl && this.rangeRequests && this.streamingLoad)
    const probePromise: Promise<RangeProbeResult | null> = canProbeRange
      ? probeRangeSupport(this.subUrl!, this.fetchOptions(true)).catch(() => null)
      : Promise.resolve(null)

    let idxData = this.idxContent
    if (!idxData) {
      if (!this.idxUrl) {
        throw createSubtitleDiagnosticError('MISSING_INPUT', 'No IDX content or URL provided.', { format: 'vobsub' })
      }
      idxData = await fetchSubtitleText(
        this.idxUrl,
        this.fetchOptions(false, (progress) => this.emitLoadProgress('vobsub', progress, 0))
      )
    }
    if (this.disposed) return
    this.onDemandIdxData = idxData

    let filePositions: Float64Array = new Float64Array(0)
    let usedWorker = await this.ensureVobSubWorkerSession()
    if (usedWorker && this.state.sessionId) {
      try {
        const idxResponse = await sendToWorker({
          type: 'loadVobSubIdx',
          sessionId: this.state.sessionId,
          idxContent: idxData
        })
        if (idxResponse.type === 'vobSubProgress') {
          if (idxResponse.count === 0) {
            throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
              format: 'vobsub'
            })
          }
          filePositions = idxResponse.filePositions ?? new Float64Array(0)
          this.applyVobSubIndexState(idxResponse.metadata, idxResponse.timestamps, true, false, true)
          this.state.workerReady = true
          this.emitWorkerState(true, true, this.state.sessionId)
        } else if (idxResponse.type === 'error') {
          throw new Error(idxResponse.message)
        }
      } catch (error) {
        if (error instanceof SubtitleDiagnosticError && error.code === 'BAD_IDX') {
          throw error
        }
        usedWorker = false
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'VobSub worker IDX load failed, falling back to main-thread rendering.',
            {
              format: 'vobsub',
              details: { reason: error instanceof Error ? error.message : String(error) }
            }
          )
        )
      }
    }

    if (!usedWorker) {
      await this.yieldToMain()
      if (this.disposed) return
      this.vobsubParser = new VobSubParserLowLevel({
        debug: this.debug,
        onWarning: (warning) => this.emitWarning(warning)
      })
      this.vobsubParser.loadFromIdx(idxData)
      filePositions = this.vobsubParser.getCueFilePositions()
      this.applyVobSubIndexState(this.vobsubParser.getMetadata(), this.vobsubParser.getTimestamps(), true, false, false)
    }

    const probe = await probePromise
    if (this.disposed) return

    const canActivateOnDemand =
      canProbeRange &&
      probe !== null &&
      probe.supportsRange &&
      probe.confirmedPartial === true &&
      probe.size !== null &&
      probe.size >= ON_DEMAND_VOBSUB_MIN_BYTES &&
      areFilePositionsValidForOnDemand(filePositions, probe.size)

    if (canActivateOnDemand) {
      const totalBytes = probe!.size!
      if (usedWorker && this.state.sessionId) {
        const sizeResp = await sendToWorker({
          type: 'setVobSubTotalSize',
          sessionId: this.state.sessionId,
          totalBytes
        })
        if (sizeResp.type === 'error') {
          throw new Error(sizeResp.message)
        }
      } else {
        this.vobsubParser?.setSubTotalSize(totalBytes)
      }
      if (this.disposed) return

      this.onDemandActive = true
      this.onDemandTotalBytes = totalBytes
      this.onDemandEtag = probe!.etag ?? null
      this.onDemandFilePositions = filePositions
      this.onDemandFetchedRanges = []
      this.onDemandInFlight = []
      this.onDemandFallbackPromise = null
      this.onDemandBytesFetched = 0
      this.cueEnds = this.buildDefaultCueEnds(this.state.timestamps)

      this.isLoaded = true
      if (usedWorker) {
        this.state.workerReady = true
        this.emitWorkerState(true, true, this.state.sessionId)
      }
      if (this.state.metadata) {
        this.setParserMetadata(this.state.metadata)
        this.emitIndexed('vobsub', this.state.metadata, false)
      }
      this.emitLoadProgress(
        'vobsub',
        {
          loaded: 0,
          total: totalBytes,
          ratio: 0,
          rangeSupported: true,
          strategy: 'range-chunks'
        },
        this.state.timestamps.length
      )

      // Kick off the initial coalesced Range fetch around the current playback position
      // in parallel with backend/offscreen setup so TTFC completes in 2 RTTs total.
      const initialIndex = this.findCurrentIndex(this.video.currentTime + this.timeOffset)
      if (initialIndex >= 0) {
        void this.ensureOnDemandCueLoaded(initialIndex, false).catch(() => {})
      }
      return
    }

    let subData: Uint8Array
    if (this.subContent) {
      subData = new Uint8Array(this.subContent)
      this.emitLoadProgress('vobsub', this.memoryProgress(subData.byteLength), this.state.timestamps.length)
    } else {
      if (!this.subUrl) {
        throw createSubtitleDiagnosticError('MISSING_INPUT', 'No SUB content or URL provided.', { format: 'vobsub' })
      }
      // If our upfront probe already confirmed the server does not support Range,
      // skip probing a second time and stream directly via a single GET.
      const preferRangeForFull = probe !== null ? probe.supportsRange : this.rangeRequests && this.streamingLoad
      const fetched = await fetchSubtitleAsset(
        this.subUrl,
        this.fetchOptions(preferRangeForFull, (progress) =>
          this.emitLoadProgress('vobsub', progress, this.state.timestamps.length)
        )
      )
      subData = fetched.data
      this.emitLoadProgress(
        'vobsub',
        {
          loaded: subData.byteLength,
          total: fetched.total ?? subData.byteLength,
          ratio: 1,
          rangeSupported: fetched.rangeSupported,
          strategy: fetched.strategy
        },
        this.state.timestamps.length
      )
    }

    if (usedWorker && this.state.sessionId) {
      const transferable = createTransferableBuffer(subData, Boolean(this.subContent))
      const attachResponse = await sendToWorker({
        type: 'attachVobSubData',
        sessionId: this.state.sessionId,
        subData: transferable
      })
      if (attachResponse.type === 'vobSubProgress') {
        this.applyVobSubIndexState(attachResponse.metadata, attachResponse.timestamps, false, true, true)
        this.state.workerReady = true
        await this.loadCueTable()
        this.isLoaded = true
        this.emitWorkerState(true, true, this.state.sessionId)
        return
      } else if (attachResponse.type === 'error') {
        throw new Error(attachResponse.message)
      }
    }

    if (!this.vobsubParser) {
      this.vobsubParser = new VobSubParserLowLevel({
        debug: this.debug,
        onWarning: (warning) => this.emitWarning(warning)
      })
      this.vobsubParser.loadFromIdx(idxData)
    }
    this.vobsubParser.attachSubData(subData)
    const metadata = this.vobsubParser.getMetadata()
    this.state.timestamps = this.vobsubParser.getTimestamps()
    this.state.metadata = metadata
    this.isLoaded = true
    this.setParserMetadata(metadata)
    this.emitIndexed('vobsub', metadata, false)
  }

  private buildDefaultCueEnds(starts: Float64Array): Float64Array {
    const ends = new Float64Array(starts.length)
    for (let i = 0; i < starts.length; i++) {
      ends[i] = starts[i + 1] ?? starts[i] + 5000
    }
    return ends
  }

  private getCueByteSpan(index: number, widened = false): { start: number; end: number } | null {
    const positions = this.onDemandFilePositions
    if (!positions || index < 0 || index >= positions.length || this.onDemandTotalBytes <= 0) return null
    const start = positions[index]
    if (start >= this.onDemandTotalBytes) return null

    if (widened) {
      return {
        start,
        end: Math.min(this.onDemandTotalBytes, start + ON_DEMAND_VOBSUB_MAX_CUE_BYTES)
      }
    }

    let nextPos = -1
    for (let j = index + 1; j < positions.length; j++) {
      if (positions[j] > start) {
        nextPos = positions[j]
        break
      }
    }

    const rawEnd =
      nextPos > start
        ? Math.min(nextPos, start + ON_DEMAND_VOBSUB_MAX_CUE_BYTES)
        : start + ON_DEMAND_VOBSUB_LAST_CUE_BYTES
    const end = Math.min(this.onDemandTotalBytes, rawEnd)
    return end > start ? { start, end } : null
  }

  private isByteSpanTracked(start: number, end: number): boolean {
    if (end <= start) return true
    const ranges = this.onDemandFetchedRanges
    let cursor = start
    for (let i = 0; i < ranges.length; i++) {
      const r = ranges[i]
      if (r.end <= cursor) continue
      if (r.start > cursor) return false
      cursor = r.end
      if (cursor >= end) return true
    }
    return false
  }

  private recordFetchedRange(start: number, end: number): void {
    if (end <= start) return
    const ranges = this.onDemandFetchedRanges
    ranges.push({ start, end })
    ranges.sort((a, b) => a.start - b.start)
    let write = 0
    for (let i = 1; i < ranges.length; i++) {
      if (ranges[i].start <= ranges[write].end) {
        ranges[write].end = Math.max(ranges[write].end, ranges[i].end)
      } else {
        write++
        ranges[write] = ranges[i]
      }
    }
    ranges.length = write + 1
  }

  private untrackByteSpan(start: number, end: number): void {
    if (end <= start) return
    const next: Array<{ start: number; end: number }> = []
    for (const r of this.onDemandFetchedRanges) {
      if (r.end <= start || r.start >= end) {
        next.push(r)
        continue
      }
      if (r.start < start) next.push({ start: r.start, end: start })
      if (r.end > end) next.push({ start: end, end: r.end })
    }
    this.onDemandFetchedRanges = next
  }

  private computeCoalescedWindow(
    index: number,
    widened = false
  ): { start: number; end: number; cueStartIndex: number; cueEndIndex: number } | null {
    const positions = this.onDemandFilePositions
    const cueSpan = this.getCueByteSpan(index, widened)
    if (!positions || !cueSpan) return null

    const windowStart = cueSpan.start
    const targetEnd = Math.min(
      this.onDemandTotalBytes,
      Math.max(cueSpan.end, windowStart + ON_DEMAND_VOBSUB_WINDOW_BYTES)
    )

    let windowEnd = cueSpan.end
    let cueEndIndex = index

    for (let i = index; i < positions.length; i++) {
      const span = this.getCueByteSpan(i, false)
      if (!span || span.start < windowStart) continue
      if (span.end <= targetEnd) {
        windowEnd = Math.max(windowEnd, span.end)
        cueEndIndex = i
      } else {
        break
      }
    }

    if (widened) {
      windowEnd = Math.max(windowEnd, cueSpan.end)
    } else {
      for (const range of this.onDemandFetchedRanges) {
        if (range.start > windowStart && range.start < windowEnd && range.start >= cueSpan.end) {
          windowEnd = range.start
          while (cueEndIndex > index) {
            const span = this.getCueByteSpan(cueEndIndex, false)
            if (span && span.end <= windowEnd) break
            cueEndIndex--
          }
          break
        }
      }
    }

    let cueStartIndex = index
    while (cueStartIndex > 0 && positions[cueStartIndex - 1] === windowStart) {
      cueStartIndex--
    }

    return { start: windowStart, end: windowEnd, cueStartIndex, cueEndIndex }
  }

  private async ensureOnDemandCueLoaded(index: number, widened = false): Promise<void> {
    if (!this.onDemandActive || this.disposed) return
    if (this.onDemandFallbackPromise) {
      await this.onDemandFallbackPromise
      return
    }

    const cueSpan = this.getCueByteSpan(index, widened)
    if (!cueSpan) return

    if (!widened && this.isByteSpanTracked(cueSpan.start, cueSpan.end)) {
      if (this.state.useWorker || this.vobsubParser?.hasSubRangeForCue(index)) {
        return
      }
      // Rust's 32 MiB LRU evicted this chunk; untrack and re-fetch cleanly.
      this.untrackByteSpan(cueSpan.start, cueSpan.end)
    }

    // Deduplicate against any in-flight window that already covers this cue.
    const existing = this.onDemandInFlight.find((f) => f.start <= cueSpan.start && f.end >= cueSpan.end)
    if (existing) {
      await existing.promise
      return
    }

    const win = this.computeCoalescedWindow(index, widened)
    if (!win || win.end <= win.start) return

    const task = (async () => {
      let fetchResult
      try {
        fetchResult = await fetchByteRange(this.subUrl!, win.start, win.end - 1, {
          signal: this.lifecycleSignal,
          expectedEtag: this.onDemandEtag
        })
      } catch (error) {
        if (this.disposed || this.lifecycleSignal.aborted) return
        await this.fallbackToFullSubDownload(error instanceof Error ? error.message : String(error))
        return
      }

      if (this.disposed || !this.onDemandActive) return

      if (fetchResult.kind === 'fallback') {
        await this.fallbackToFullSubDownload(fetchResult.reason)
        return
      }

      if (fetchResult.etag && !this.onDemandEtag) {
        this.onDemandEtag = fetchResult.etag
      }

      const receivedStart = fetchResult.start
      const receivedEnd = receivedStart + fetchResult.data.byteLength
      if (receivedEnd < cueSpan.end && receivedEnd < this.onDemandTotalBytes) {
        await this.fallbackToFullSubDownload('Short HTTP Range response did not cover target cue')
        return
      }

      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const transferable = createTransferableBuffer(fetchResult.data, false)
        const resp = await sendToWorker({
          type: 'addVobSubSubRange',
          sessionId: this.state.sessionId,
          startOffset: receivedStart,
          data: transferable,
          cueStartIndex: win.cueStartIndex,
          cueEndIndex: win.cueEndIndex
        })
        if (this.disposed || !this.onDemandActive) return
        if (resp.type === 'error') {
          await this.fallbackToFullSubDownload(resp.message)
          return
        }
        if (resp.type === 'vobSubRangeAdded' && this.cueEnds) {
          for (let i = 0; i < resp.refinedIndices.length; i++) {
            const cueIdx = resp.refinedIndices[i]
            const endTime = resp.refinedEndTimes[i]
            if (cueIdx < this.cueEnds.length && Number.isFinite(endTime) && endTime >= 0) {
              this.cueEnds[cueIdx] = endTime
            }
          }
        }
      } else if (this.vobsubParser) {
        this.vobsubParser.addSubRange(receivedStart, fetchResult.data)
        if (this.cueEnds) {
          for (let i = win.cueStartIndex; i <= win.cueEndIndex && i < this.cueEnds.length; i++) {
            if (this.vobsubParser.hasSubRangeForCue(i)) {
              const endTime = this.vobsubParser.getCueEndTime(i)
              if (Number.isFinite(endTime) && endTime >= 0) {
                this.cueEnds[i] = endTime
              }
            }
          }
        }
      }

      this.recordFetchedRange(receivedStart, receivedEnd)
      this.onDemandBytesFetched = Math.min(
        this.onDemandTotalBytes,
        this.onDemandBytesFetched + fetchResult.data.byteLength
      )
      this.emitLoadProgress(
        'vobsub',
        {
          loaded: this.onDemandBytesFetched,
          total: this.onDemandTotalBytes,
          ratio: this.onDemandTotalBytes > 0 ? Math.min(1, this.onDemandBytesFetched / this.onDemandTotalBytes) : null,
          rangeSupported: true,
          strategy: 'range-chunks'
        },
        this.state.timestamps.length
      )
    })()

    const entry = { start: win.start, end: win.end, promise: task }
    this.onDemandInFlight.push(entry)
    try {
      await task
    } finally {
      const pos = this.onDemandInFlight.indexOf(entry)
      if (pos >= 0) this.onDemandInFlight.splice(pos, 1)
    }
  }

  private fallbackToFullSubDownload(reason: string): Promise<void> {
    if (this.disposed) return Promise.resolve()
    if (!this.onDemandActive && !this.onDemandFallbackPromise) return Promise.resolve()
    if (this.onDemandFallbackPromise) return this.onDemandFallbackPromise

    this.onDemandFallbackPromise = (async () => {
      this.emitWarning(
        createSubtitleWarning('RANGE_FALLBACK', 'VobSub on-demand range loading fell back to full .sub download.', {
          format: 'vobsub',
          details: { reason }
        })
      )

      if (!this.subUrl) {
        this.onDemandActive = false
        return
      }

      const fetched = await fetchSubtitleAsset(
        this.subUrl,
        this.fetchOptions(false, (progress) => this.emitLoadProgress('vobsub', progress, this.state.timestamps.length))
      )
      if (this.disposed) return

      const subData = fetched.data
      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const transferable = createTransferableBuffer(subData, false)
        const attachResponse = await sendToWorker({
          type: 'attachVobSubData',
          sessionId: this.state.sessionId,
          subData: transferable
        })
        if (this.disposed) return
        if (attachResponse.type === 'error') {
          throw new Error(attachResponse.message)
        }
        this.onDemandActive = false
        this.onDemandFetchedRanges = []
        this.onDemandInFlight = []
        await this.loadCueTable()
      } else {
        if (!this.vobsubParser && this.onDemandIdxData) {
          this.vobsubParser = new VobSubParserLowLevel({
            debug: this.debug,
            onWarning: (warning) => this.emitWarning(warning)
          })
          this.vobsubParser.loadFromIdx(this.onDemandIdxData)
        }
        this.vobsubParser?.attachSubData(subData)
        this.onDemandActive = false
        this.onDemandFetchedRanges = []
        this.onDemandInFlight = []
      }

      this.emitLoadProgress(
        'vobsub',
        {
          loaded: subData.byteLength,
          total: fetched.total ?? subData.byteLength,
          ratio: 1,
          rangeSupported: false,
          strategy: fetched.strategy
        },
        this.state.timestamps.length
      )
      this.lastRenderedIndex = -1
      this.renderPausedFrame()
    })().finally(() => {
      this.onDemandFallbackPromise = null
    })

    return this.onDemandFallbackPromise
  }

  protected override prepareCueForOffscreen(index: number): Promise<void> | null {
    if (!this.onDemandActive || index < 0) return null
    const span = this.getCueByteSpan(index, false)
    if (!span || this.isByteSpanTracked(span.start, span.end)) return null
    return this.ensureOnDemandCueLoaded(index, false)
  }

  protected override handleOffscreenRangeMiss(index: number, issue: string): Promise<boolean> | null {
    if (!this.onDemandActive || index < 0) return null
    const widened = issue === 'RANGE_TRUNCATED'
    const span = this.getCueByteSpan(index, false)
    if (span) this.untrackByteSpan(span.start, span.end)
    return this.ensureOnDemandCueLoaded(index, widened).then(
      () => !this.disposed,
      () => false
    )
  }

  private async loadOnMainThread(subData: Uint8Array, idxData?: string, useMksSource: boolean = false): Promise<void> {
    await this.yieldToMain()

    this.vobsubParser = new VobSubParserLowLevel({
      debug: this.debug,
      onWarning: (warning) => this.emitWarning(warning)
    })

    await new Promise<void>((resolve, reject) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        try {
          if (useMksSource) {
            this.vobsubParser!.loadFromMks(subData)
          } else if (idxData) {
            this.vobsubParser!.loadFromData(idxData, subData)
          } else {
            this.vobsubParser!.loadFromSubOnly(subData)
          }
          this.state.timestamps = this.vobsubParser!.getTimestamps()
          this.state.metadata = this.vobsubParser!.getMetadata()
          this.isLoaded = true
          this.setParserMetadata(this.state.metadata)
          this.emitIndexed('vobsub', this.state.metadata, false)
          resolve()
        } catch (error) {
          reject(error)
        }
      })
    })
  }

  protected getWorkerRendererState(): WorkerRendererState {
    return this.state
  }

  /** Yield to main thread to prevent UI blocking */
  private yieldToMain(): Promise<void> {
    const globalScheduler = (globalThis as unknown as { scheduler?: { yield?: () => Promise<void> } }).scheduler
    if (globalScheduler && typeof globalScheduler.yield === 'function') {
      return globalScheduler.yield()
    }
    return new Promise((resolve) => setTimeout(resolve, 0))
  }

  protected renderAtTime(time: number): SubtitleData | undefined {
    const index = this.findCurrentIndex(time)
    return index < 0 ? undefined : this.renderAtIndex(index)
  }

  protected findCurrentIndex(time: number): number {
    if (this.state.useWorker && this.state.workerReady) {
      return this.findIndexInCueTable(time)
    }
    return this.vobsubParser?.findIndexAtTimestamp(time) ?? -1
  }

  /** Synchronous lookup against the worker's cue table; mirrors the core parser's find_index_at_timestamp. */
  private findIndexInCueTable(time: number): number {
    const starts = this.state.timestamps
    const ends = this.cueEnds
    if (!ends || starts.length === 0) return -1

    const timeMs = Math.max(0, Math.floor(time * 1000))
    let low = 0
    let high = starts.length
    while (low < high) {
      const mid = low + ((high - low) >> 1)
      if (starts[mid] <= timeMs) low = mid + 1
      else high = mid
    }
    const index = low > 0 ? low - 1 : 0
    if (timeMs < starts[index] || timeMs >= ends[index]) return -1
    return index
  }

  /** Fetch cue end times once, after the worker holds the SUB data. Falls back to next-start ends. */
  private async loadCueTable(): Promise<void> {
    const starts = this.state.timestamps
    let ends: Float64Array | null = null
    try {
      const response = await sendToWorker({ type: 'getVobSubTimestamps', sessionId: this.state.sessionId! })
      const received = (response as { endTimestamps?: Float64Array }).endTimestamps
      if (received && received.length === starts.length) ends = received
    } catch {
      /* fall back below */
    }
    if (!ends) {
      ends = new Float64Array(starts.length)
      for (let i = 0; i < starts.length; i++) ends[i] = starts[i + 1] ?? starts[i] + 5000
    }
    this.cueEnds = ends
    this.lastRenderedIndex = -1
    this.renderPausedFrame()
  }

  protected renderAtIndex(index: number): SubtitleData | undefined {
    if (this.state.frameCache.has(index)) {
      return this.state.frameCache.get(index) ?? undefined
    }

    if (this.state.useWorker && this.state.workerReady) {
      // Start async render if not already pending
      if (!this.state.pendingRenders.has(index)) {
        const renderTask = (async () => {
          try {
            if (this.onDemandActive) {
              await this.ensureOnDemandCueLoaded(index, false)
              if (this.disposed) return { frame: null, renderIssue: null }
            }

            let response = await sendToWorker({
              type: 'renderVobSubAtIndex',
              sessionId: this.state.sessionId!,
              index
            })

            // Recover cleanly if Rust LRU evicted the range or a packet spanned past the initial window
            if (
              !this.disposed &&
              this.onDemandActive &&
              response.type === 'vobSubFrame' &&
              !response.frame &&
              (response.renderIssue === 'RANGE_MISSING' || response.renderIssue === 'RANGE_TRUNCATED')
            ) {
              const span = this.getCueByteSpan(index, false)
              if (span) this.untrackByteSpan(span.start, span.end)
              const widened = response.renderIssue === 'RANGE_TRUNCATED'
              await this.ensureOnDemandCueLoaded(index, widened)
              if (this.disposed) return { frame: null, renderIssue: null }
              response = await sendToWorker({
                type: 'renderVobSubAtIndex',
                sessionId: this.state.sessionId!,
                index
              })
              if (
                !this.disposed &&
                this.onDemandActive &&
                response.type === 'vobSubFrame' &&
                !response.frame &&
                response.renderIssue === 'RANGE_TRUNCATED'
              ) {
                await this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window')
                if (this.disposed) return { frame: null, renderIssue: null }
                response = await sendToWorker({
                  type: 'renderVobSubAtIndex',
                  sessionId: this.state.sessionId!,
                  index
                })
              }
            }

            if (response.type === 'vobSubFrame') {
              return {
                frame: response.frame ? convertFrameData(response.frame) : null,
                renderIssue: response.renderIssue?.trim() || null
              }
            }

            return { frame: null, renderIssue: null }
          } catch {
            return { frame: null, renderIssue: null }
          }
        })()

        const renderPromise = renderTask.then(({ frame }) => frame)

        this.state.pendingRenders.set(index, renderPromise)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        renderTask.then(({ frame, renderIssue }) => {
          if (!this.disposed) {
            setCachedFrame(this.state, index, frame, renderIssue)
          }
          this.state.pendingRenders.delete(index)
          this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        })
      }
      this.watchPendingRender(index, this.state.pendingRenders.get(index)!)
      // Return undefined to indicate async loading in progress
      return undefined
    }

    if (this.onDemandActive && (!this.vobsubParser || !this.vobsubParser.hasSubRangeForCue(index))) {
      if (!this.state.pendingRenders.has(index)) {
        const renderTask = (async () => {
          try {
            await this.ensureOnDemandCueLoaded(index, false)
            if (this.disposed || !this.vobsubParser) return { frame: null, renderIssue: null }
            let frame = this.vobsubParser.renderAtIndex(index) ?? null
            let renderIssue = this.vobsubParser.getLastRenderIssue()
            if (
              !frame &&
              this.onDemandActive &&
              (renderIssue === 'RANGE_MISSING' || renderIssue === 'RANGE_TRUNCATED')
            ) {
              const span = this.getCueByteSpan(index, false)
              if (span) this.untrackByteSpan(span.start, span.end)
              await this.ensureOnDemandCueLoaded(index, renderIssue === 'RANGE_TRUNCATED')
              if (this.disposed || !this.vobsubParser) return { frame: null, renderIssue: null }
              frame = this.vobsubParser.renderAtIndex(index) ?? null
              renderIssue = this.vobsubParser.getLastRenderIssue()
              if (!frame && this.onDemandActive && renderIssue === 'RANGE_TRUNCATED') {
                await this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window')
                if (this.disposed || !this.vobsubParser) return { frame: null, renderIssue: null }
                frame = this.vobsubParser.renderAtIndex(index) ?? null
                renderIssue = this.vobsubParser.getLastRenderIssue()
              }
            }
            return { frame, renderIssue }
          } catch {
            return { frame: null, renderIssue: null }
          }
        })()

        const renderPromise = renderTask.then(({ frame }) => frame)
        this.state.pendingRenders.set(index, renderPromise)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        renderTask.then(({ frame, renderIssue }) => {
          if (!this.disposed) {
            setCachedFrame(this.state, index, frame, renderIssue)
          }
          this.state.pendingRenders.delete(index)
          this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        })
      }
      this.watchPendingRender(index, this.state.pendingRenders.get(index)!)
      return undefined
    }

    const rendered = this.vobsubParser?.renderAtIndex(index) ?? null
    const renderIssue = this.vobsubParser?.getLastRenderIssue() ?? null
    if (!rendered && this.onDemandActive && (renderIssue === 'RANGE_MISSING' || renderIssue === 'RANGE_TRUNCATED')) {
      const span = this.getCueByteSpan(index, false)
      if (span) this.untrackByteSpan(span.start, span.end)
      if (!this.state.pendingRenders.has(index)) {
        const retryTask = (async () => {
          try {
            await this.ensureOnDemandCueLoaded(index, renderIssue === 'RANGE_TRUNCATED')
            if (this.disposed || !this.vobsubParser) return { frame: null, renderIssue: null }
            let frame = this.vobsubParser.renderAtIndex(index) ?? null
            let issue = this.vobsubParser.getLastRenderIssue()
            if (!frame && this.onDemandActive && issue === 'RANGE_TRUNCATED') {
              await this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window')
              if (this.disposed || !this.vobsubParser) return { frame: null, renderIssue: null }
              frame = this.vobsubParser.renderAtIndex(index) ?? null
              issue = this.vobsubParser.getLastRenderIssue()
            }
            return { frame, renderIssue: issue }
          } catch {
            return { frame: null, renderIssue: null }
          }
        })()
        const retryPromise = retryTask.then(({ frame }) => frame)
        this.state.pendingRenders.set(index, retryPromise)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        retryTask.then(({ frame, renderIssue: issue }) => {
          if (!this.disposed) {
            setCachedFrame(this.state, index, frame, issue)
          }
          this.state.pendingRenders.delete(index)
          this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        })
      }
      this.watchPendingRender(index, this.state.pendingRenders.get(index)!)
      return undefined
    }
    setCachedFrame(this.state, index, rendered, renderIssue)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ?? undefined
  }

  protected buildCueMetadata(index: number): SubtitleCueMetadata | null {
    if (this.vobsubParser) {
      return this.vobsubParser.getCueMetadata(index)
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.cueEnds?.[index] ?? this.state.timestamps[index + 1] ?? startTime + 5000
    const frame = this.state.frameCache.get(index) ?? null
    const offscreenFrame = this.getOffscreenFrameMetadata(index)

    return {
      index,
      format: 'vobsub',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: metadata.screenWidth,
      screenHeight: metadata.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : (offscreenFrame?.bounds ?? null),
      compositionCount: frame?.compositionData.length ?? offscreenFrame?.compositionCount ?? 0,
      language: metadata.language ?? null,
      trackId: metadata.trackId ?? null
    }
  }

  protected isPendingRender(index: number): boolean {
    return this.state.pendingRenders.has(index)
  }

  protected onSeek(): void {
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearVobSubCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.vobsubParser?.clearCache()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearVobSubCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.vobsubParser?.clearCache()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  async prefetchRange(startIndex: number, endIndex: number): Promise<void> {
    const safeStart = Math.max(0, Math.min(startIndex, endIndex))
    const safeEnd = Math.min(Math.max(startIndex, endIndex), this.state.timestamps.length - 1)

    for (let index = safeStart; index <= safeEnd; index++) {
      if (this.state.frameCache.has(index)) continue
      const result = this.renderAtIndex(index)
      if (result === undefined && this.state.pendingRenders.has(index)) {
        await this.state.pendingRenders.get(index)
      }
    }
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    await this.prefetchRange(currentIndex - before, currentIndex + after)
  }

  /** Get performance statistics for VobSub renderer */
  getStats(): SubtitleRendererStats {
    const baseStats = this.getBaseStats()
    return {
      ...baseStats,
      usingWorker: this.state.useWorker && this.state.workerReady,
      cachedFrames: this.state.frameCache.size,
      pendingRenders: this.state.pendingRenders.size,
      totalEntries: this.state.timestamps.length || (this.vobsubParser?.getTimestamps().length ?? 0)
    }
  }

  /** Enable or disable debanding filter */
  setDebandEnabled(enabled: boolean): void {
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'setVobSubDebandEnabled', sessionId: this.state.sessionId!, enabled }).catch(() => {})
    }
    this.vobsubParser?.setDebandEnabled(enabled)
    this.invalidatePresentation()
    // Clear cache to force re-render with new settings
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Set debanding threshold (0-255, default: 64) */
  setDebandThreshold(threshold: number): void {
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'setVobSubDebandThreshold', sessionId: this.state.sessionId!, threshold }).catch(() => {})
    }
    this.vobsubParser?.setDebandThreshold(threshold)
    this.invalidatePresentation()
    // Clear cache to force re-render with new settings
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Set debanding sample range in pixels (1-64, default: 15) */
  setDebandRange(range: number): void {
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'setVobSubDebandRange', sessionId: this.state.sessionId!, range }).catch(() => {})
    }
    this.vobsubParser?.setDebandRange(range)
    this.invalidatePresentation()
    // Clear cache to force re-render with new settings
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Check if debanding is enabled */
  get debandEnabled(): boolean {
    return this.vobsubParser?.debandEnabled ?? true
  }

  dispose(): void {
    super.dispose()
    this.onDemandActive = false
    this.onDemandTotalBytes = 0
    this.onDemandEtag = null
    this.onDemandFilePositions = null
    this.onDemandFetchedRanges = []
    this.onDemandInFlight = []
    this.onDemandFallbackPromise = null
    this.onDemandIdxData = null
    this.onDemandBytesFetched = 0
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.releaseWorkerSession(this.state)
    this.vobsubParser?.dispose()
    this.vobsubParser = null
  }
}

/** High-level DVB overlay renderer bound to a video element. */
export class DvbRenderer extends BaseVideoSubtitleRenderer implements LiveSubtitleRenderer {
  private dvbParser: DvbParser | null = null
  private endTimestamps: Float64Array = new Float64Array(0)
  private state = createWorkerState()
  private streamOperationQueue: Promise<void> = Promise.resolve()
  private streamGeneration = 0
  private onLoading?: () => void
  private onLoaded?: () => void
  private onError?: (error: Error) => void

  constructor(options: VideoSubtitleOptions) {
    super(options, 'dvb')
    this.onLoading = options.onLoading
    this.onLoaded = options.onLoaded
    this.onError = options.onError
    applyCacheLimit(this.state, this.cacheLimit)
    this.startInit()
  }

  protected async loadSubtitles(): Promise<void> {
    try {
      this.emitEvent({ type: 'loading', format: 'dvb' })
      this.onLoading?.()

      if (this.subContent) {
        const data = new Uint8Array(this.subContent)
        this.emitLoadProgress('dvb', this.memoryProgress(data.byteLength), 0)
        await this.loadDvbBuffer(data, true)
        this.onLoaded?.()
        return
      }

      if (!this.subUrl) {
        await this.beginDvbPushSession()
        this.onLoaded?.()
        return
      }

      if (!this.streamingLoad) {
        const { data, strategy, rangeSupported, total } = await fetchSubtitleAsset(
          this.subUrl,
          this.fetchOptions(this.rangeRequests, (progress) =>
            this.emitLoadProgress('dvb', progress, this.state.timestamps.length)
          )
        )
        this.emitLoadProgress(
          'dvb',
          { loaded: data.byteLength, total: total ?? data.byteLength, ratio: 1, rangeSupported, strategy },
          0
        )
        await this.loadDvbBuffer(data, false)
        this.onLoaded?.()
        return
      }

      await this.loadDvbStreaming(this.subUrl)
      this.onLoaded?.()
    } catch (error) {
      if (this.disposed) return
      const resolvedError = normalizeSubtitleError(error, { format: 'dvb' })
      this.emitEvent({ type: 'error', format: 'dvb', error: resolvedError })
      this.onError?.(resolvedError)
    }
  }

  /** Resolve an append response, which may carry only changed entries, to the full lists. */
  private mergeDvbTimestamps(response: {
    timestamps: Float64Array
    endTimestamps: Float64Array
    timestampBase?: number
  }): { timestamps: Float64Array; endTimestamps: Float64Array } {
    const base = response.timestampBase
    if (base === undefined) return { timestamps: response.timestamps, endTimestamps: response.endTimestamps }
    return {
      timestamps: spliceTimestamps(this.state.timestamps, base, response.timestamps),
      endTimestamps: spliceTimestamps(this.endTimestamps, base, response.endTimestamps)
    }
  }

  private applyDvbIndexState(
    metadata: SubtitleParserMetadata,
    timestamps: Float64Array,
    endTimestamps: Float64Array,
    partial: boolean,
    usingWorker: boolean
  ): void {
    this.state.metadata = metadata
    this.state.timestamps = timestamps
    this.endTimestamps = endTimestamps
    this.setParserMetadata(metadata)
    this.emitIndexed('dvb', metadata, partial)
    if (!this.isLoaded && timestamps.length > 0) {
      this.isLoaded = true
      if (usingWorker) {
        this.state.workerReady = true
        this.emitWorkerState(true, true, this.state.sessionId)
      }
    }
  }

  private async beginDvbPushSession(): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const response = await sendToWorker({ type: 'beginDvb', sessionId: this.state.sessionId })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'dvbProgress') throw new Error('Unexpected DVB worker response')

        this.applyDvbIndexState(response.metadata, response.timestamps, response.endTimestamps, true, true)
        this.state.workerReady = true
        this.isLoaded = true
        this.emitWorkerState(true, true, this.state.sessionId)
        return
      } catch (workerError) {
        this.state.useWorker = false
        this.releaseWorkerSession(this.state)
        this.state.sessionId = null
        this.emitWorkerState(false, false, null, true)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'DVB worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'dvb',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    await this.yieldToMain()
    this.dvbParser = new DvbParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
    this.dvbParser.reset()
    const metadata = this.dvbParser.getMetadata()
    this.applyDvbIndexState(metadata, this.dvbParser.getTimestamps(), this.dvbParser.getEndTimestamps(), true, false)
    this.isLoaded = true
  }

  private enqueueStreamOperation<T>(operation: () => Promise<T>): Promise<T> {
    const run = async (): Promise<T> => {
      try {
        await this.waitUntilInitialized()
        return await operation()
      } catch (error) {
        const resolvedError = normalizeSubtitleError(error, { format: 'dvb' })
        this.emitEvent({ type: 'error', format: 'dvb', error: resolvedError })
        this.onError?.(resolvedError)
        throw resolvedError
      }
    }
    const result = this.streamOperationQueue.then(run, run)
    this.streamOperationQueue = result.then(
      () => undefined,
      () => undefined
    )
    return result
  }

  /** Append a chunk to the active DVB stream and return the number of newly indexed cues. */
  append(data: SubtitleStreamChunk): Promise<number> {
    return this.enqueueStreamOperation(async () => {
      const chunk = data instanceof Uint8Array ? data : new Uint8Array(data)
      if (chunk.byteLength === 0) return 0

      let added: number
      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const response = await sendToWorker({
          type: 'appendDvb',
          sessionId: this.state.sessionId,
          data: createTransferableBuffer(chunk, true)
        })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'dvbProgress') throw new Error('Unexpected DVB worker response')
        added = response.added
        const { timestamps, endTimestamps } = this.mergeDvbTimestamps(response)
        if (added > 0) {
          this.applyDvbIndexState(response.metadata, timestamps, endTimestamps, true, true)
        } else {
          this.state.metadata = response.metadata
          this.state.timestamps = timestamps
          this.endTimestamps = endTimestamps
        }
      } else {
        if (!this.dvbParser) throw new Error('DVB parser is not initialized')
        added = this.dvbParser.feed(chunk)
        if (added > 0) {
          this.applyDvbIndexState(
            this.dvbParser.getMetadata(),
            this.dvbParser.getTimestamps(),
            this.dvbParser.getEndTimestamps(),
            true,
            false
          )
        }
      }

      if (added > 0) this.refreshStreamPresentation()
      return added
    })
  }

  /** Flush incomplete trailing DVB input and return the total indexed cue count. */
  flush(): Promise<number> {
    return this.enqueueStreamOperation(async () => {
      let count: number
      if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
        const response = await sendToWorker({ type: 'finishDvb', sessionId: this.state.sessionId })
        if (response.type === 'error') throw new Error(response.message)
        if (response.type !== 'dvbProgress') throw new Error('Unexpected DVB worker response')
        count = response.count
        this.applyDvbIndexState(response.metadata, response.timestamps, response.endTimestamps, false, true)
      } else {
        if (!this.dvbParser) throw new Error('DVB parser is not initialized')
        count = this.dvbParser.finishFeed()
        this.applyDvbIndexState(
          this.dvbParser.getMetadata(),
          this.dvbParser.getTimestamps(),
          this.dvbParser.getEndTimestamps(),
          false,
          false
        )
      }

      this.refreshStreamPresentation()
      return count
    })
  }

  /** Reset the DVB stream while keeping the renderer and canvas ready for more chunks. */
  reset(): Promise<void> {
    return this.enqueueStreamOperation(async () => {
      this.streamGeneration++
      try {
        if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
          const response = await sendToWorker({ type: 'resetDvb', sessionId: this.state.sessionId })
          if (response.type === 'error') throw new Error(response.message)
          if (response.type !== 'dvbProgress') throw new Error('Unexpected DVB worker response')
          this.applyDvbIndexState(response.metadata, response.timestamps, response.endTimestamps, true, true)
        } else {
          if (!this.dvbParser) throw new Error('DVB parser is not initialized')
          this.dvbParser.reset()
          this.applyDvbIndexState(
            this.dvbParser.getMetadata(),
            this.dvbParser.getTimestamps(),
            this.dvbParser.getEndTimestamps(),
            true,
            false
          )
        }

        this.state.frameCache.clear()
        this.state.renderIssues.clear()
        this.state.pendingRenders.clear()
        this.clearStreamPresentation()
        this.emitCacheChange(0, 0)
      } finally {
        this.streamGeneration++
      }
    })
  }

  private async loadDvbBuffer(data: Uint8Array, preserveSource: boolean): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const transferableData = createTransferableBuffer(data, preserveSource)
        const loadResponse = await sendToWorker({
          type: 'loadDvb',
          sessionId: this.state.sessionId,
          data: transferableData
        })

        if (loadResponse.type === 'dvbLoaded') {
          this.state.workerReady = true
          this.state.metadata = loadResponse.metadata
          this.state.timestamps = loadResponse.timestamps
          this.endTimestamps = loadResponse.endTimestamps
          this.isLoaded = true
          this.setParserMetadata(loadResponse.metadata)
          this.emitIndexed('dvb', loadResponse.metadata, false)
          this.emitWorkerState(true, true, this.state.sessionId)
          return
        } else if (loadResponse.type === 'error') {
          throw new Error(loadResponse.message)
        }
      } catch (workerError) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'DVB worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'dvb',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    await this.loadOnMainThread(data)
  }

  private async loadDvbStreaming(url: string): Promise<void> {
    let usedWorker = false
    let indexedOnce = false

    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        this.emitWorkerState(true, false, this.state.sessionId)
        const begin = await sendToWorker({ type: 'beginDvb', sessionId: this.state.sessionId })
        if (begin.type === 'error') throw new Error(begin.message)
        usedWorker = true
      } catch (workerError) {
        this.state.useWorker = false
        usedWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
        this.emitWarning(
          createSubtitleWarning(
            'WORKER_FALLBACK',
            'DVB worker initialization failed, falling back to main-thread rendering.',
            {
              format: 'dvb',
              details: { reason: workerError instanceof Error ? workerError.message : String(workerError) }
            }
          )
        )
      }
    }

    if (!usedWorker) {
      await this.yieldToMain()
      this.dvbParser = new DvbParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
      this.dvbParser.reset()
    }

    try {
      const { data, strategy, rangeSupported, total } = await fetchSubtitleAsset(
        url,
        this.fetchOptions(this.rangeRequests, (progress) =>
          this.emitLoadProgress('dvb', progress, this.state.timestamps.length)
        ),
        async (chunk, progress) => {
          if (chunk.byteLength === 0) return

          if (usedWorker && this.state.sessionId) {
            const transferable = createTransferableBuffer(chunk, true)
            const response = await sendToWorker({
              type: 'appendDvb',
              sessionId: this.state.sessionId,
              data: transferable
            })
            if (response.type === 'dvbProgress') {
              const { timestamps, endTimestamps } = this.mergeDvbTimestamps(response)
              if (response.added > 0 || !indexedOnce) {
                this.applyDvbIndexState(response.metadata, timestamps, endTimestamps, true, true)
                indexedOnce = true
              } else {
                this.state.timestamps = timestamps
                this.endTimestamps = endTimestamps
                this.state.metadata = response.metadata
              }
            } else if (response.type === 'error') {
              throw new Error(response.message)
            }
          } else if (this.dvbParser) {
            const added = this.dvbParser.feed(chunk)
            if (added > 0 || !indexedOnce) {
              const metadata = this.dvbParser.getMetadata()
              this.applyDvbIndexState(
                metadata,
                this.dvbParser.getTimestamps(),
                this.dvbParser.getEndTimestamps(),
                true,
                false
              )
              indexedOnce = true
            }
          }

          this.emitLoadProgress('dvb', progress, this.state.timestamps.length)
        }
      )

      if (usedWorker && this.state.sessionId) {
        const finish = await sendToWorker({ type: 'finishDvb', sessionId: this.state.sessionId })
        if (finish.type === 'dvbProgress') {
          this.applyDvbIndexState(finish.metadata, finish.timestamps, finish.endTimestamps, false, true)
          this.state.workerReady = true
          this.isLoaded = true
          this.emitWorkerState(true, true, this.state.sessionId)
        } else if (finish.type === 'error') {
          throw new Error(finish.message)
        }
      } else if (this.dvbParser) {
        this.dvbParser.finishFeed()
        const metadata = this.dvbParser.getMetadata()
        this.state.timestamps = this.dvbParser.getTimestamps()
        this.endTimestamps = this.dvbParser.getEndTimestamps()
        this.state.metadata = metadata
        this.isLoaded = true
        this.setParserMetadata(metadata)
        this.emitIndexed('dvb', metadata, false)
        if (metadata.cueCount === 0) {
          this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
        }
      }

      this.emitLoadProgress(
        'dvb',
        {
          loaded: data.byteLength,
          total: total ?? data.byteLength,
          ratio: 1,
          rangeSupported,
          strategy: strategy as AssetFetchStrategy
        },
        this.state.timestamps.length
      )
    } catch (error) {
      if (usedWorker) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.releaseWorkerSession(this.state)
      }
      if (this.disposed) throw error
      this.emitWarning(
        createSubtitleWarning('RANGE_FALLBACK', 'Progressive DVB load failed; retrying with a full buffer fetch.', {
          format: 'dvb',
          details: { reason: error instanceof Error ? error.message : String(error) }
        })
      )
      const { data } = await fetchSubtitleAsset(url, this.fetchOptions(this.rangeRequests))
      await this.loadDvbBuffer(data, false)
    }
  }

  private async loadOnMainThread(data: Uint8Array): Promise<void> {
    await this.yieldToMain()

    this.dvbParser = new DvbParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })

    await new Promise<void>((resolve) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        const count = this.dvbParser!.load(data)
        this.state.timestamps = this.dvbParser!.getTimestamps()
        this.endTimestamps = this.dvbParser!.getEndTimestamps()
        this.state.metadata = this.dvbParser!.getMetadata()
        this.isLoaded = true
        this.setParserMetadata(this.state.metadata)
        this.emitIndexed('dvb', this.state.metadata, false)
        if (count === 0) {
          this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
        }
        resolve()
      })
    })
  }

  protected getWorkerRendererState(): WorkerRendererState {
    return this.state
  }

  /** Yield to main thread to prevent UI blocking */
  private yieldToMain(): Promise<void> {
    // Use scheduler.yield if available (Chrome 115+)
    const globalScheduler = (globalThis as unknown as { scheduler?: { yield?: () => Promise<void> } }).scheduler
    if (globalScheduler && typeof globalScheduler.yield === 'function') {
      return globalScheduler.yield()
    }
    // Fallback to setTimeout
    return new Promise((resolve) => setTimeout(resolve, 0))
  }

  protected renderAtTime(time: number): SubtitleData | undefined {
    const index = this.findCurrentIndex(time)
    return index < 0 ? undefined : this.renderAtIndex(index)
  }

  protected findCurrentIndex(time: number): number {
    if (this.state.useWorker && this.state.workerReady) {
      const timeMs = time * 1000
      const index = binarySearchTimestamp(this.state.timestamps, timeMs)
      return index >= 0 && timeMs < (this.endTimestamps[index] ?? this.state.timestamps[index]) ? index : -1
    }
    return this.dvbParser?.findIndexAtTimestamp(time) ?? -1
  }

  protected renderAtIndex(index: number): SubtitleData | undefined {
    if (this.state.frameCache.has(index)) {
      return this.state.frameCache.get(index) ?? undefined
    }

    if (this.state.useWorker && this.state.workerReady) {
      if (!this.state.pendingRenders.has(index)) {
        const generation = this.streamGeneration
        const renderTask = sendToWorker({
          type: 'renderDvbAtIndex',
          sessionId: this.state.sessionId!,
          index
        }).then((response) => {
          if (response.type === 'dvbFrame') {
            return {
              frame: response.frame ? convertFrameData(response.frame) : null,
              renderIssue: response.renderIssue?.trim() || null
            }
          }

          return { frame: null, renderIssue: null }
        })

        const renderPromise = renderTask.then(({ frame }) => frame)

        this.state.pendingRenders.set(index, renderPromise)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        renderTask.then(({ frame, renderIssue }) => {
          if (generation !== this.streamGeneration || this.disposed) return
          setCachedFrame(this.state, index, frame, renderIssue)
          this.state.pendingRenders.delete(index)
          this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
        })
      }
      this.watchPendingRender(index, this.state.pendingRenders.get(index)!)
      // Return undefined to indicate async loading in progress
      return undefined
    }

    const rendered = this.dvbParser?.renderAtIndex(index) ?? null
    setCachedFrame(this.state, index, rendered, this.dvbParser?.getLastRenderIssue() ?? null)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ?? undefined
  }

  protected buildCueMetadata(index: number): SubtitleCueMetadata | null {
    if (this.dvbParser) {
      return this.dvbParser.getCueMetadata(index)
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.endTimestamps[index] ?? startTime
    const frame = this.state.frameCache.get(index) ?? null
    const offscreenFrame = this.getOffscreenFrameMetadata(index)

    return {
      index,
      format: 'dvb',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: metadata.screenWidth,
      screenHeight: metadata.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : (offscreenFrame?.bounds ?? null),
      compositionCount: frame?.compositionData.length ?? offscreenFrame?.compositionCount ?? 0
    }
  }

  protected isPendingRender(index: number): boolean {
    return this.state.pendingRenders.has(index)
  }

  protected onSeek(): void {
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearDvbCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.dvbParser?.clearCache()
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = -1
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearDvbCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.dvbParser?.clearCache()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  async prefetchRange(startIndex: number, endIndex: number): Promise<void> {
    const safeStart = Math.max(0, Math.min(startIndex, endIndex))
    const safeEnd = Math.min(Math.max(startIndex, endIndex), this.state.timestamps.length - 1)

    for (let index = safeStart; index <= safeEnd; index++) {
      if (this.state.frameCache.has(index)) continue
      const result = this.renderAtIndex(index)
      if (result === undefined && this.state.pendingRenders.has(index)) {
        await this.state.pendingRenders.get(index)
      }
    }
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    await this.prefetchRange(currentIndex - before, currentIndex + after)
  }

  /** Get performance statistics for DVB renderer */
  getStats(): SubtitleRendererStats {
    const baseStats = this.getBaseStats()
    return {
      ...baseStats,
      usingWorker: this.state.useWorker && this.state.workerReady,
      cachedFrames: this.state.frameCache.size,
      pendingRenders: this.state.pendingRenders.size,
      totalEntries: this.state.timestamps.length || (this.dvbParser?.getTimestamps().length ?? 0)
    }
  }

  dispose(): void {
    this.streamGeneration++
    super.dispose()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.releaseWorkerSession(this.state)
    this.dvbParser?.dispose()
    this.dvbParser = null
    this.endTimestamps = new Float64Array(0)
  }
}

/**
 * High-level VobSub subtitle renderer with Web Worker support.
 * Compatible with the old libpgs-js API.
 */

/** Create a video subtitle renderer with automatic format detection. */
export function createAutoSubtitleRenderer(
  options: AutoVideoSubtitleOptions
): PgsRenderer | VobSubRenderer | DvbRenderer {
  const format = detectSubtitleFormat({
    data: options.subContent,
    idxContent: options.idxContent,
    fileName: options.fileName,
    subUrl: options.subUrl,
    idxUrl: options.idxUrl
  })

  if (format === 'pgs') {
    return new PgsRenderer(options)
  }

  if (format === 'dvb') {
    return new DvbRenderer(options)
  }

  if (format === 'vobsub') {
    return new VobSubRenderer(options)
  }

  throw new Error('Unable to detect subtitle format for video renderer')
}
