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
  getCachedFrame,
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

function clampFiniteDisplaySetting(value: number | undefined, fallback: number, min: number, max: number): number {
  const resolved = value !== undefined && Number.isFinite(value) ? value : fallback
  return Math.max(min, Math.min(max, resolved))
}

function normalizeDisplaySettings(
  settings: Partial<SubtitleDisplaySettings> | undefined,
  base: SubtitleDisplaySettings
): SubtitleDisplaySettings {
  if (!settings) return { ...base }
  const rawAspect = settings.aspectMode ?? base.aspectMode
  const aspectMode =
    rawAspect === 'stretch' || rawAspect === 'contain' || rawAspect === 'cover'
      ? rawAspect
      : DEFAULT_DISPLAY_SETTINGS.aspectMode
  const rawAlign = settings.horizontalAlign ?? base.horizontalAlign
  const horizontalAlign =
    rawAlign === 'left' || rawAlign === 'center' || rawAlign === 'right'
      ? rawAlign
      : DEFAULT_DISPLAY_SETTINGS.horizontalAlign
  return {
    scale: clampFiniteDisplaySetting(settings.scale, base.scale, 0.1, 3.0),
    aspectMode,
    verticalOffset: clampFiniteDisplaySetting(settings.verticalOffset, base.verticalOffset, -50, 50),
    horizontalOffset: clampFiniteDisplaySetting(settings.horizontalOffset, base.horizontalOffset, -50, 50),
    horizontalAlign,
    bottomPadding: clampFiniteDisplaySetting(settings.bottomPadding, base.bottomPadding, 0, 50),
    safeArea: clampFiniteDisplaySetting(settings.safeArea, base.safeArea, 0, 25),
    opacity: clampFiniteDisplaySetting(settings.opacity, base.opacity, 0, 1)
  }
}

function toCanvasPixelSize(cssSize: number, pixelRatio: number): number {
  return Math.max(1, Math.round(cssSize * pixelRatio))
}

const ON_DEMAND_VOBSUB_MIN_BYTES = 1 * 1024 * 1024
const ON_DEMAND_VOBSUB_WINDOW_BYTES = 256 * 1024
const ON_DEMAND_VOBSUB_LAST_CUE_BYTES = 65_536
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

type CueRenderOutcome = { status: 'ready'; data: SubtitleData } | { status: 'empty' } | { status: 'pending' }

interface OffscreenFrameMetadata {
  width: number | null
  height: number | null
  bounds: SubtitleCueBounds | null
  compositionCount: number
}

interface WorkerRenderDispatchResult {
  frame: SubtitleData | null
  renderIssue: string | null
  skipped?: boolean
}

type WorkerRenderDispatcher = (index: number, epoch: number) => Promise<WorkerRenderDispatchResult>

interface QueuedUrgentWorkerRender {
  index: number
  generation: number
  promise: Promise<SubtitleData | null>
  resolve: (frame: SubtitleData | null) => void
  dispatchWorker: WorkerRenderDispatcher
}

interface QueuedOffscreenPresent {
  time: number
  index: number
  token: number
  epoch: number
  sessionId: string
  canvasWidth: number
  canvasHeight: number
  displaySettings: SubtitleDisplaySettings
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

const RENDER_TIME_WINDOW = 60

const FORCE_RENDER_INDEX = -2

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
  protected frameScheduler: VideoFrameScheduler | null = null
  protected isLoaded: boolean = false
  protected lastRenderedIndex: number = -1
  protected lastRenderedTime: number = -1
  protected disposed: boolean = false
  protected resizeObserver: ResizeObserver | null = null
  protected tempCanvas: HTMLCanvasElement | null = null
  protected tempCtx: CanvasRenderingContext2D | null = null
  protected lastRenderedData: SubtitleData | null = null
  protected clearStaleWhilePending = false
  protected lastCueIndex: number | null = null
  protected currentCueMetadata: SubtitleCueMetadata | null = null
  protected parserMetadata: SubtitleParserMetadata | null = null

  protected displaySettings: SubtitleDisplaySettings = { ...DEFAULT_DISPLAY_SETTINGS }
  private _timeOffset: number = 0
  protected cacheLimit: number = 24
  protected prefetchBefore: number = 0
  protected prefetchAfter: number = 0
  protected streamingLoad: boolean = true
  protected rangeRequests: boolean = false
  protected allowRangeResume: boolean = true
  protected maxSubtitleBytes?: number
  private hasEmittedLoaded = false
  protected readonly lifecycle: AbortController = new AbortController()
  protected onEvent?: (event: SubtitleRendererEvent) => void
  protected onWarning?: (warning: SubtitleDiagnosticWarning) => void
  protected currentRendererBackend: SubtitleRendererBackend | null = null
  protected debug: boolean
  protected lastRenderInfo: SubtitleLastRenderInfo | null = null
  protected lastDirtyRect: { x: number; y: number; width: number; height: number } | null = null
  protected canvasNeedsFullClear = true
  private canvasSizedOnce = false
  private lastCanvasStyleLeft = ''
  private lastCanvasStyleTop = ''
  private lastCanvasStyleWidth = ''
  private lastCanvasStyleHeight = ''

  private loadedMetadataHandler: (() => void) | null = null
  private seekedHandler: (() => void) | null = null
  private windowResizeHandler: (() => void) | null = null
  private initPromise: Promise<void> | null = null

  protected webgpuRenderer: WebGPURenderer | null = null
  protected useWebGPU: boolean = false
  protected onWebGPUFallback?: () => void

  protected webgl2Renderer: WebGL2Renderer | null = null
  protected useWebGL2: boolean = false
  protected onWebGL2Fallback?: () => void

  private static readonly OFFSCREEN_METADATA_CACHE_LIMIT = 256
  private static readonly PREFETCH_BATCH_SIZE = 4

  protected readonly offscreenRenderOption: boolean
  protected readonly frameAwareSync: boolean
  protected pendingWorkerOffscreen = false
  protected useWorkerOffscreen = false
  protected canvasPixelWidth = 1
  protected canvasPixelHeight = 1
  private presentationToken = 0
  protected seekGeneration = 0
  protected prefetchToken = 0
  private urgentRenderInFlight = false
  private queuedUrgentRender: QueuedUrgentWorkerRender | null = null
  private activePrefetchCount = 0
  private pendingSessionEpochSync = false
  private offscreenPresentInFlight = false
  private queuedOffscreenPresent: QueuedOffscreenPresent | null = null
  private offscreenAttachPromise: Promise<void> | null = null
  private offscreenTransferPending = false
  private offscreenFrameMetadata = new Map<number, OffscreenFrameMetadata>()
  private lastSynchronizedTime: number | null = null
  private lastPresentedFrames: number | null = null

  protected perfStats: {
    framesRendered: number
    framesDropped: number
    renderTimes: Float64Array
    renderTimeCount: number
    renderTimeHead: number
    lastRenderTime: number
    fpsTimestamps: number[]
    fpsHead: number
    lastFrameTime: number
  } = {
    framesRendered: 0,
    framesDropped: 0,
    renderTimes: new Float64Array(RENDER_TIME_WINDOW),
    renderTimeCount: 0,
    renderTimeHead: 0,
    lastRenderTime: 0,
    fpsTimestamps: [],
    fpsHead: 0,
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
    this.displaySettings = normalizeDisplaySettings(options.displaySettings, DEFAULT_DISPLAY_SETTINGS)
    this.timeOffset = options.timeOffset ?? 0
    this.cacheLimit = Math.max(0, Math.floor(options.cacheLimit ?? 24))
    this.prefetchBefore = Math.max(0, Math.floor(options.prefetchWindow?.before ?? 0))
    this.prefetchAfter = Math.max(0, Math.floor(options.prefetchWindow?.after ?? 0))
    this.streamingLoad = options.streamingLoad !== false
    this.rangeRequests = options.rangeRequests === true
    this.allowRangeResume = options.rangeRequests !== false
    this.maxSubtitleBytes = options.maxSubtitleBytes
  }

  protected fetchOptions(
    preferRange: boolean,
    onProgress?: (progress: AssetFetchProgress) => void,
    extra?: Partial<AssetFetchOptions>
  ): AssetFetchOptions {
    return {
      preferRange,
      allowResume: this.allowRangeResume,
      onProgress,
      signal: this.lifecycle.signal,
      maxBytes: this.maxSubtitleBytes,
      ...extra
    }
  }

  protected get lifecycleSignal(): AbortSignal {
    return this.lifecycle.signal
  }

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
    this.lastRenderedIndex = FORCE_RENDER_INDEX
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

  private evictExpiredFpsTimestamps(now: number): void {
    const ts = this.perfStats.fpsTimestamps
    let head = this.perfStats.fpsHead
    const len = ts.length
    while (head < len && now - ts[head] >= 1000) {
      head++
    }
    this.perfStats.fpsHead = head
    if (head > 0 && (head === len || (head >= 64 && head * 2 >= len))) {
      this.perfStats.fpsTimestamps = head === len ? [] : ts.slice(head)
      this.perfStats.fpsHead = 0
    }
  }

  protected getBaseStats(): Omit<
    SubtitleRendererStats,
    'usingWorker' | 'cachedFrames' | 'pendingRenders' | 'totalEntries'
  > {
    const now = performance.now()
    this.evictExpiredFpsTimestamps(now)

    const renderTimes = this.perfStats.renderTimes
    const count = this.perfStats.renderTimeCount
    let sum = 0
    let maxRenderTime = 0
    let minRenderTime = count > 0 ? Number.POSITIVE_INFINITY : 0
    for (let i = 0; i < count; i++) {
      const value = renderTimes[i]
      sum += value
      if (value > maxRenderTime) maxRenderTime = value
      if (value < minRenderTime) minRenderTime = value
    }
    const avgRenderTime = count > 0 ? sum / count : 0

    return {
      framesRendered: this.perfStats.framesRendered,
      framesDropped: this.perfStats.framesDropped,
      avgRenderTime: Math.round(avgRenderTime * 100) / 100,
      maxRenderTime: Math.round(maxRenderTime * 100) / 100,
      minRenderTime: Math.round(minRenderTime * 100) / 100,
      lastRenderTime: Math.round(this.perfStats.lastRenderTime * 100) / 100,
      renderFps: this.perfStats.fpsTimestamps.length - this.perfStats.fpsHead,
      currentIndex: this.lastRenderedIndex >= 0 ? this.lastRenderedIndex : -1,
      syncMode: this.getSynchronizationMode()
    }
  }

  /** Get the active video synchronization clock. */
  getSynchronizationMode(): SubtitleSynchronizationMode {
    if (this.frameScheduler) return this.frameScheduler.mode
    return supportsFrameAwareSync(this.video, this.frameAwareSync) ? 'video-frame' : 'animation-frame'
  }

  /** Update prefetch window around the active cue in-place. */
  setPrefetchWindow(window?: { before?: number; after?: number }): void {
    this.prefetchBefore = Math.max(0, Math.floor(window?.before ?? 0))
    this.prefetchAfter = Math.max(0, Math.floor(window?.after ?? 0))
  }

  /** Enable or disable debug diagnostics capture in-place. */
  setDebug(debug: boolean): void {
    this.debug = Boolean(debug)
  }

  /** Set display settings and force re-render */
  setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void {
    const prev = this.displaySettings
    const next = normalizeDisplaySettings(settings, prev)

    if (
      next.scale === prev.scale &&
      next.aspectMode === prev.aspectMode &&
      next.verticalOffset === prev.verticalOffset &&
      next.horizontalOffset === prev.horizontalOffset &&
      next.horizontalAlign === prev.horizontalAlign &&
      next.bottomPadding === prev.bottomPadding &&
      next.safeArea === prev.safeArea &&
      next.opacity === prev.opacity
    ) {
      return
    }

    this.displaySettings = next

    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
    this.invalidatePresentation()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

  /** Reset display settings to defaults */
  resetDisplaySettings(): void {
    this.displaySettings = { ...DEFAULT_DISPLAY_SETTINGS }
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
    this.invalidatePresentation()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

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

  protected async waitUntilInitialized(): Promise<void> {
    await this.initPromise
    if (this.disposed) {
      throw new Error(`${this.format.toUpperCase()} renderer has been disposed`)
    }
  }

  protected getCueEndTime(_index: number): number | null {
    return null
  }

  protected refreshStreamPresentation(): void {
    if (this.disposed || !this.isLoaded) return
    const currentTime = this.video.currentTime + this.timeOffset
    const nextIndex = this.findCurrentIndex(currentTime)
    if (nextIndex === this.lastRenderedIndex) {
      if (nextIndex >= 0 && this.currentCueMetadata) {
        const nextEndTime = this.getCueEndTime(nextIndex)
        if (nextEndTime !== null && nextEndTime !== this.currentCueMetadata.endTime) {
          const updated = this.buildCueMetadata(nextIndex)
          if (updated) this.currentCueMetadata = updated
        }
      }
      return
    }
    this.invalidatePresentation()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.lastRenderedTime = -1
    this.renderPausedFrame()
  }

  protected clearStreamPresentation(): void {
    this.invalidatePresentation()
    this.queuedOffscreenPresent = null
    this.lastSynchronizedTime = null
    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.lastRenderedData = null
    this.lastCueIndex = null
    this.currentCueMetadata = null
    this.lastRenderInfo = null
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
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

  protected async init(): Promise<void> {
    await Promise.resolve()
    if (this.disposed) return
    this.createCanvas()
    await Promise.resolve()
    if (this.disposed) return
    await this.loadSubtitles()
    if (this.disposed) {
      this.cleanupDisposedResources()
      return
    }
    await this.ensureWorkerOffscreenAttached()
    if (this.disposed) {
      this.cleanupDisposedResources()
      return
    }
    this.startRenderLoop()
  }

  protected activateProgressivePresentation(): void {
    if (this.disposed || !this.canvas) return
    if (this.pendingWorkerOffscreen) {
      const state = this.getWorkerRendererState()
      if (state.useWorker && state.workerReady && state.sessionId) {
        void this.ensureWorkerOffscreenAttached().then(() => {
          if (!this.disposed) this.startRenderLoop()
        })
        return
      }
      if (!state.useWorker) {
        this.fallbackPendingOffscreenToCanvas2D()
        if (!this.disposed) this.startRenderLoop()
        return
      }
      return
    }
    if (!this.offscreenTransferPending) {
      this.startRenderLoop()
    }
  }

  protected resetProgressiveStateForFallback(workerFailed: boolean): void {
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.isLoaded = false
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.lastRenderedTime = -1
    this.lastRenderedData = null
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
    this.offscreenFrameMetadata.clear()

    if (!this.useWorkerOffscreen && !this.offscreenTransferPending) {
      if (workerFailed && this.pendingWorkerOffscreen) {
        this.fallbackPendingOffscreenToCanvas2D()
      }
      return
    }

    const state = this.getWorkerRendererState()
    if (state.sessionId) {
      sendToWorker({ type: 'detachOffscreenCanvas', sessionId: state.sessionId }).catch(() => {})
    }
    this.useWorkerOffscreen = false
    this.offscreenTransferPending = false
    this.offscreenAttachPromise = null

    if (this.disposed) return

    if (workerFailed || !state.useWorker) {
      this.pendingWorkerOffscreen = false
      this.recreateCanvasForMainThreadFallback()
    } else if (this.ownsCanvas) {
      // A canvas transferred via transferControlToOffscreen() cannot be transferred twice;
      // replace it with a fresh owned canvas so the replacement worker session can attach.
      this.removeOwnedCanvas()
      this.canvas = document.createElement('canvas')
      this.ownsCanvas = true
      this.canvasSizedOnce = false
      this.mountOverlayCanvas(this.canvas)
      this.pendingWorkerOffscreen = true
      this.updateCanvasSize()
    }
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
      this.lastRenderedIndex = FORCE_RENDER_INDEX
      this.lastRenderedTime = -1
      this.lastSynchronizedTime = null
      this.lastRenderedData = null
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

  private fallbackPendingOffscreenToCanvas2D(): void {
    this.pendingWorkerOffscreen = false
    this.initCanvas2D()
    this.updateCanvasSize()
  }

  protected ensureWorkerOffscreenAttached(): Promise<void> {
    if (this.disposed) return Promise.resolve()
    if (this.offscreenAttachPromise) return this.offscreenAttachPromise
    if (!this.pendingWorkerOffscreen || !this.canvas) return Promise.resolve()

    const state = this.getWorkerRendererState()
    if (!state.useWorker || !state.workerReady || !state.sessionId) {
      this.fallbackPendingOffscreenToCanvas2D()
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
        await sendToWorker({ type: 'detachOffscreenCanvas', sessionId }).catch(() => {})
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
      if (this.disposed) return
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
    this.canvasSizedOnce = false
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
    this.offscreenPresentInFlight = false
    this.queuedOffscreenPresent = null
    this.offscreenFrameMetadata.clear()
    if (state.sessionId) {
      sendToWorker({ type: 'detachOffscreenCanvas', sessionId: state.sessionId }).catch(() => {})
    }
    this.recreateCanvasForMainThreadFallback()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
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
    if (!this.offscreenFrameMetadata.has(index)) return null
    const value = this.offscreenFrameMetadata.get(index)!
    this.offscreenFrameMetadata.delete(index)
    this.offscreenFrameMetadata.set(index, value)
    return value
  }

  protected setOffscreenFrameMetadata(index: number, meta: OffscreenFrameMetadata): void {
    if (this.offscreenFrameMetadata.has(index)) {
      this.offscreenFrameMetadata.delete(index)
    }
    this.offscreenFrameMetadata.set(index, meta)
    while (this.offscreenFrameMetadata.size > BaseVideoSubtitleRenderer.OFFSCREEN_METADATA_CACHE_LIMIT) {
      const oldestKey = this.offscreenFrameMetadata.keys().next().value
      if (oldestKey === undefined) break
      this.offscreenFrameMetadata.delete(oldestKey)
    }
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

  protected setParserMetadata(metadata: SubtitleParserMetadata | null, emitLoaded = true): void {
    this.parserMetadata = metadata
    if (metadata && emitLoaded && !this.hasEmittedLoaded) {
      this.hasEmittedLoaded = true
      this.emitEvent({ type: 'loaded', format: this.format, metadata })
    }
  }

  protected emitWorkerState(enabled: boolean, ready: boolean, sessionId: string | null, fallback = false): void {
    this.emitEvent({ type: 'worker-state', enabled, ready, sessionId, fallback })
  }

  protected emitCacheChange(cachedFrames: number, pendingRenders: number): void {
    if (!this.onEvent) return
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
      const width = toCanvasPixelSize(bounds.width, pixelRatio)
      const height = toCanvasPixelSize(bounds.height, pixelRatio)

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
      const width = toCanvasPixelSize(bounds.width, pixelRatio)
      const height = toCanvasPixelSize(bounds.height, pixelRatio)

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

  private initCanvas2D(): void {
    if (this.disposed || !this.canvas) return
    this.ctx = this.canvas.getContext('2d')
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
    this.useWebGPU = false
    this.useWebGL2 = false
    this.emitRendererBackend('canvas2d')
    this.reconcileBackendPresentation()
  }

  protected hasStartedPresentation(): boolean {
    return this.frameScheduler !== null
  }

  private reconcileBackendPresentation(): void {
    if (this.disposed) return
    this.invalidatePresentation()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.lastRenderedTime = -1
    if (this.hasStartedPresentation()) this.renderPausedFrame()
  }

  protected onSeek(): void {}

  private getDevicePixelRatio(): number {
    const devicePixelRatio =
      Number.isFinite(window.devicePixelRatio) && window.devicePixelRatio > 0 ? window.devicePixelRatio : 1
    return this.devicePixelRatioCap === null ? devicePixelRatio : Math.min(devicePixelRatio, this.devicePixelRatioCap)
  }

  private getCanvasMountOffset(videoRect?: DOMRect): { x: number; y: number } {
    if (!this.overlayContainer) return { x: 0, y: 0 }

    const containerElement = this.getContainerElement(this.overlayContainer)
    if (typeof containerElement.getBoundingClientRect !== 'function') return { x: 0, y: 0 }

    const rect = videoRect ?? this.video.getBoundingClientRect()
    const containerRect = containerElement.getBoundingClientRect()
    const rectLeft = rect.left ?? rect.x
    const rectTop = rect.top ?? rect.y
    const containerLeft = containerRect.left ?? containerRect.x
    const containerTop = containerRect.top ?? containerRect.y
    return {
      x: Number.isFinite(rectLeft) && Number.isFinite(containerLeft) ? rectLeft - containerLeft : 0,
      y: Number.isFinite(rectTop) && Number.isFinite(containerTop) ? rectTop - containerTop : 0
    }
  }

  protected getVideoContentBounds(videoRect?: DOMRect): { x: number; y: number; width: number; height: number } {
    const rect = videoRect ?? this.video.getBoundingClientRect()
    if (!Number.isFinite(rect.width) || !Number.isFinite(rect.height) || rect.width <= 0 || rect.height <= 0) {
      return { x: 0, y: 0, width: 0, height: 0 }
    }
    const videoWidth =
      Number.isFinite(this.video.videoWidth) && this.video.videoWidth > 0 ? this.video.videoWidth : rect.width
    const videoHeight =
      Number.isFinite(this.video.videoHeight) && this.video.videoHeight > 0 ? this.video.videoHeight : rect.height

    const elementAspect = rect.width / rect.height
    const videoAspect = videoWidth / videoHeight

    let contentWidth: number
    let contentHeight: number
    let contentX: number
    let contentY: number

    if (Math.abs(elementAspect - videoAspect) < 0.01) {
      contentWidth = rect.width
      contentHeight = rect.height
      contentX = 0
      contentY = 0
    } else if (elementAspect > videoAspect) {
      contentHeight = rect.height
      contentWidth = rect.height * videoAspect
      contentX = (rect.width - contentWidth) / 2
      contentY = 0
    } else {
      contentWidth = rect.width
      contentHeight = rect.width / videoAspect
      contentX = 0
      contentY = (rect.height - contentHeight) / 2
    }

    return { x: contentX, y: contentY, width: contentWidth, height: contentHeight }
  }

  protected updateCanvasSize(): void {
    if (!this.canvas) return

    const videoRect = this.video.getBoundingClientRect()
    const bounds = this.getVideoContentBounds(videoRect)
    const width =
      bounds.width > 0
        ? bounds.width
        : Number.isFinite(this.video.videoWidth) && this.video.videoWidth > 0
          ? this.video.videoWidth
          : 1920
    const height =
      bounds.height > 0
        ? bounds.height
        : Number.isFinite(this.video.videoHeight) && this.video.videoHeight > 0
          ? this.video.videoHeight
          : 1080

    const pixelRatio = this.getDevicePixelRatio()
    const pixelWidth = toCanvasPixelSize(width, pixelRatio)
    const pixelHeight = toCanvasPixelSize(height, pixelRatio)

    const mountOffset = this.getCanvasMountOffset(videoRect)
    const styleLeft = `${mountOffset.x + bounds.x}px`
    const styleTop = `${mountOffset.y + bounds.y}px`
    const styleWidth = `${bounds.width}px`
    const styleHeight = `${bounds.height}px`

    const offscreenMode = this.useWorkerOffscreen || this.pendingWorkerOffscreen || this.offscreenTransferPending
    const pixelSizeChanged =
      !this.canvasSizedOnce ||
      pixelWidth !== this.canvasPixelWidth ||
      pixelHeight !== this.canvasPixelHeight ||
      (!offscreenMode && (this.canvas.width !== pixelWidth || this.canvas.height !== pixelHeight))

    const styleChanged =
      !this.canvasSizedOnce ||
      styleLeft !== this.lastCanvasStyleLeft ||
      styleTop !== this.lastCanvasStyleTop ||
      styleWidth !== this.lastCanvasStyleWidth ||
      styleHeight !== this.lastCanvasStyleHeight

    if (!pixelSizeChanged && !styleChanged) {
      return
    }

    this.canvasSizedOnce = true

    if (styleChanged) {
      this.canvas.style.left = styleLeft
      this.canvas.style.top = styleTop
      this.canvas.style.width = styleWidth
      this.canvas.style.height = styleHeight
      this.lastCanvasStyleLeft = styleLeft
      this.lastCanvasStyleTop = styleTop
      this.lastCanvasStyleWidth = styleWidth
      this.lastCanvasStyleHeight = styleHeight
    }

    if (!pixelSizeChanged) {
      return
    }

    this.canvasPixelWidth = pixelWidth
    this.canvasPixelHeight = pixelHeight
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true

    if (offscreenMode) {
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

      if (this.useWebGPU && this.webgpuRenderer) {
        this.webgpuRenderer.updateSize(pixelWidth, pixelHeight)
      } else if (this.useWebGL2 && this.webgl2Renderer) {
        this.webgl2Renderer.updateSize(pixelWidth, pixelHeight)
      }
    }

    this.lastRenderedIndex = -1
    this.lastRenderedTime = -1
    this.invalidatePresentation()
    if (this.hasStartedPresentation()) {
      this.renderPausedFrame()
    }
  }

  protected abstract loadSubtitles(): Promise<void>
  protected abstract renderAtTime(time: number): SubtitleData | undefined
  protected abstract findCurrentIndex(time: number): number
  protected abstract getRenderOutcome(index: number): CueRenderOutcome
  protected abstract buildCueMetadata(
    index: number,
    frameData?: SubtitleData | null,
    includeBounds?: boolean
  ): SubtitleCueMetadata | null
  protected abstract getWorkerRendererState(): WorkerRendererState

  protected renderAtIndex(index: number): SubtitleData | undefined {
    const outcome = this.getRenderOutcome(index)
    return outcome.status === 'ready' ? outcome.data : undefined
  }

  protected startRenderLoop(): void {
    if (this.disposed || this.hasStartedPresentation()) return
    if (!this.useWorkerOffscreen && !this.pendingWorkerOffscreen && !this.offscreenTransferPending) {
      this.tempCanvas = document.createElement('canvas')
      this.tempCtx = this.tempCanvas.getContext('2d')
    }

    this.frameScheduler = new VideoFrameScheduler(this.video, this.frameAwareSync, (tick) =>
      this.renderSynchronizedFrame(tick)
    )
    if (!this.pendingWorkerOffscreen && !this.offscreenTransferPending) {
      this.renderPausedFrame()
    }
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

    this.prefetchToken++
    const cacheHit =
      !this.useWorkerOffscreen && currentIndex >= 0 && this.getWorkerRendererState().frameCache.has(currentIndex)
    const workerOffscreenPresent = this.useWorkerOffscreen
    const startTime = performance.now()
    this.presentationToken++
    const outcome = this.renderFrame(currentTime, currentIndex)
    const endTime = performance.now()

    this.lastRenderedIndex = currentIndex
    this.lastRenderedTime = currentTime

    if (workerOffscreenPresent) return

    const renderTime = endTime - startTime
    this.recordRenderPerformance(renderTime, endTime)

    if (outcome.warning) {
      this.emitWarning(outcome.warning)
    }

    const cue =
      currentIndex >= 0
        ? this.buildCueMetadata(
            currentIndex,
            outcome.status === 'pending' ? undefined : outcome.data,
            outcome.status !== 'pending'
          )
        : null
    this.emitCueChange(cue)
    if (this.debug) {
      const cacheStats = this.getCacheStats()
      this.recordLastRenderInfo({
        time: currentTime,
        index: currentIndex,
        status: outcome.status,
        backend: this.currentRendererBackend,
        usingWorker: cacheStats.usingWorker,
        cacheHit,
        renderDuration: Math.round(renderTime * 100) / 100,
        frameWidth: outcome.data?.width ?? null,
        frameHeight: outcome.data?.height ?? null,
        compositionCount: outcome.data?.compositionData.length ?? 0,
        cue,
        cache: cacheStats,
        capturedAt: endTime
      })
    }
    if (this.onEvent) {
      this.emitEvent({ type: 'stats', stats: this.getStats() })
    }
    if (currentIndex >= 0 && outcome.status !== 'pending' && (this.prefetchBefore > 0 || this.prefetchAfter > 0)) {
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
        this.lastRenderedIndex = FORCE_RENDER_INDEX
        this.renderAtMediaTime(this.getCurrentSynchronizationTime() - this.timeOffset)
      },
      () => {}
    )
  }

  protected cancelQueuedUrgentRender(): void {
    const queued = this.queuedUrgentRender
    if (!queued) return
    this.queuedUrgentRender = null
    const state = this.getWorkerRendererState()
    if (state.pendingRenders.get(queued.index) === queued.promise) {
      state.pendingRenders.delete(queued.index)
    }
    queued.resolve(null)
  }

  private scheduleSessionEpochSync(): void {
    if (this.pendingSessionEpochSync || this.disposed) return
    const state = this.getWorkerRendererState()
    if (!state.useWorker || !state.workerReady || !state.sessionId) return
    this.pendingSessionEpochSync = true
    queueMicrotask(() => {
      this.pendingSessionEpochSync = false
      if (this.disposed) return
      const currentState = this.getWorkerRendererState()
      if (!currentState.useWorker || !currentState.workerReady || !currentState.sessionId) return
      sendToWorker({
        type: 'setSessionEpoch',
        sessionId: currentState.sessionId,
        epoch: this.seekGeneration
      }).catch(() => {})
    })
  }

  protected cancelSeekWork(): void {
    this.seekGeneration++
    this.prefetchToken++
    this.queuedOffscreenPresent = null
    this.cancelQueuedUrgentRender()

    const state = this.getWorkerRendererState()
    const hadPending = state.pendingRenders.size > 0
    if (hadPending) {
      state.pendingRenders.clear()
      this.emitCacheChange(state.frameCache.size, 0)
    }

    if (this.urgentRenderInFlight || this.offscreenPresentInFlight || this.activePrefetchCount > 0) {
      this.scheduleSessionEpochSync()
    }
  }

  protected requestUrgentWorkerRender(
    index: number,
    dispatchWorker: WorkerRenderDispatcher
  ): Promise<SubtitleData | null> {
    const state = this.getWorkerRendererState()
    const existing = state.pendingRenders.get(index)
    if (existing) {
      this.watchPendingRender(index, existing)
      return existing
    }

    const generation = this.seekGeneration

    if (this.urgentRenderInFlight) {
      this.cancelQueuedUrgentRender()

      let resolveQueued!: (frame: SubtitleData | null) => void
      const queuedPromise = new Promise<SubtitleData | null>((resolve) => {
        resolveQueued = resolve
      })
      this.queuedUrgentRender = {
        index,
        generation,
        promise: queuedPromise,
        resolve: resolveQueued,
        dispatchWorker
      }
      state.pendingRenders.set(index, queuedPromise)
      this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
      this.watchPendingRender(index, queuedPromise)
      return queuedPromise
    }

    const renderPromise = this.dispatchUrgentWorkerRender(index, generation, dispatchWorker)
    this.watchPendingRender(index, renderPromise)
    return renderPromise
  }

  private dispatchUrgentWorkerRender(
    index: number,
    generation: number,
    dispatchWorker: WorkerRenderDispatcher,
    existingPromise?: Promise<SubtitleData | null>,
    resolveExisting?: (frame: SubtitleData | null) => void
  ): Promise<SubtitleData | null> {
    const state = this.getWorkerRendererState()
    this.urgentRenderInFlight = true

    let resolveOuter!: (frame: SubtitleData | null) => void
    const renderPromise =
      existingPromise ??
      new Promise<SubtitleData | null>((resolve) => {
        resolveOuter = resolve
      })
    const settleOuter = resolveExisting ?? resolveOuter

    if (!existingPromise) {
      state.pendingRenders.set(index, renderPromise)
      this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
    }

    void dispatchWorker(index, generation)
      .then(
        ({ frame, renderIssue, skipped }) => {
          const valid = !this.disposed && generation === this.seekGeneration && !skipped
          if (valid) {
            setCachedFrame(state, index, frame, renderIssue)
          }
          if (state.pendingRenders.get(index) === renderPromise) {
            state.pendingRenders.delete(index)
            this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
          }
          settleOuter(valid ? frame : null)
        },
        () => {
          if (state.pendingRenders.get(index) === renderPromise) {
            state.pendingRenders.delete(index)
            this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
          }
          settleOuter(null)
        }
      )
      .finally(() => {
        this.urgentRenderInFlight = false
        this.drainQueuedUrgentRender()
      })

    return renderPromise
  }

  private drainQueuedUrgentRender(): void {
    if (this.disposed || this.urgentRenderInFlight || !this.queuedUrgentRender) return
    const next = this.queuedUrgentRender
    this.queuedUrgentRender = null
    const state = this.getWorkerRendererState()
    if (next.generation !== this.seekGeneration || !state.useWorker || !state.workerReady || !state.sessionId) {
      if (state.pendingRenders.get(next.index) === next.promise) {
        state.pendingRenders.delete(next.index)
      }
      next.resolve(null)
      return
    }
    this.dispatchUrgentWorkerRender(next.index, next.generation, next.dispatchWorker, next.promise, next.resolve)
  }

  protected buildPrefetchOrder(currentIndex: number, before: number, after: number, total: number): number[] {
    if (total <= 0 || this.cacheLimit <= 0) return []
    const maxCount = Math.max(0, this.cacheLimit - 1)
    if (maxCount === 0) return []

    const indices: number[] = []
    const forwardEnd = Math.min(total - 1, currentIndex + Math.max(0, after))
    for (let index = currentIndex + 1; index <= forwardEnd && indices.length < maxCount; index++) {
      indices.push(index)
    }

    const backwardStart = Math.max(0, currentIndex - Math.max(0, before))
    for (let index = backwardStart; index < currentIndex && indices.length < maxCount; index++) {
      indices.push(index)
    }

    return indices
  }

  protected async prefetchIndices(
    indices: number[],
    renderSync: (index: number) => void,
    dispatchWorker: WorkerRenderDispatcher
  ): Promise<void> {
    if (this.disposed || indices.length === 0 || this.cacheLimit <= 0) return

    const state = this.getWorkerRendererState()
    const token = ++this.prefetchToken
    const generation = this.seekGeneration

    if (!state.useWorker || !state.workerReady || !state.sessionId) {
      for (const index of indices) {
        if (this.disposed || token !== this.prefetchToken || generation !== this.seekGeneration) return
        if (state.frameCache.has(index)) continue
        renderSync(index)
      }
      return
    }

    const batchSize = BaseVideoSubtitleRenderer.PREFETCH_BATCH_SIZE
    for (let offset = 0; offset < indices.length; offset += batchSize) {
      if (this.disposed || token !== this.prefetchToken || generation !== this.seekGeneration) return
      const batchPromises: Array<Promise<SubtitleData | null>> = []

      for (let i = offset; i < Math.min(offset + batchSize, indices.length); i++) {
        const index = indices[i]
        if (state.frameCache.has(index)) continue
        const existing = state.pendingRenders.get(index)
        if (existing) {
          batchPromises.push(existing)
          continue
        }

        this.activePrefetchCount++
        let resolvePrefetch!: (frame: SubtitleData | null) => void
        const prefetchPromise = new Promise<SubtitleData | null>((resolve) => {
          resolvePrefetch = resolve
        })
        state.pendingRenders.set(index, prefetchPromise)
        this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)

        void dispatchWorker(index, generation)
          .then(
            ({ frame, renderIssue, skipped }) => {
              const valid = !this.disposed && generation === this.seekGeneration && !skipped
              if (valid) {
                setCachedFrame(state, index, frame, renderIssue)
              }
              if (state.pendingRenders.get(index) === prefetchPromise) {
                state.pendingRenders.delete(index)
                this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
              }
              resolvePrefetch(valid ? frame : null)
            },
            () => {
              if (state.pendingRenders.get(index) === prefetchPromise) {
                state.pendingRenders.delete(index)
                this.emitCacheChange(state.frameCache.size, state.pendingRenders.size)
              }
              resolvePrefetch(null)
            }
          )
          .finally(() => {
            this.activePrefetchCount = Math.max(0, this.activePrefetchCount - 1)
          })

        batchPromises.push(prefetchPromise)
      }

      if (batchPromises.length > 0) {
        await Promise.all(batchPromises)
      }
    }
  }

  private recordRenderPerformance(renderTime: number, capturedAt: number, countAsDropped = true): void {
    this.perfStats.lastRenderTime = renderTime
    const windowSize = RENDER_TIME_WINDOW
    this.perfStats.renderTimes[this.perfStats.renderTimeHead] = renderTime
    this.perfStats.renderTimeHead = (this.perfStats.renderTimeHead + 1) % windowSize
    if (this.perfStats.renderTimeCount < windowSize) {
      this.perfStats.renderTimeCount++
    }
    this.perfStats.framesRendered++
    this.perfStats.fpsTimestamps.push(capturedAt)
    this.evictExpiredFpsTimestamps(capturedAt)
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
    if (this.debug) {
      const cacheStats = this.getCacheStats()
      this.recordLastRenderInfo({
        time,
        index,
        status,
        backend: this.currentRendererBackend,
        usingWorker: cacheStats.usingWorker,
        cacheHit: false,
        renderDuration: Math.round(renderTime * 100) / 100,
        frameWidth: width,
        frameHeight: height,
        compositionCount,
        cue,
        cache: cacheStats,
        capturedAt: completedAt
      })
    }
    if (this.onEvent) {
      this.emitEvent({ type: 'stats', stats: this.getStats() })
    }
  }

  protected renderFrame(time: number, index: number): RenderFrameOutcome {
    if (!this.canvas) {
      return { status: 'failed', data: null, warning: null }
    }

    if (this.useWorkerOffscreen) {
      return this.renderFrameWorkerOffscreen(time, index)
    }

    const cueOutcome: CueRenderOutcome = index >= 0 ? this.getRenderOutcome(index) : { status: 'empty' }

    if (cueOutcome.status === 'pending' && this.lastRenderedData !== null && !this.clearStaleWhilePending) {
      return { status: 'pending', data: null, warning: null }
    }

    const data = cueOutcome.status === 'ready' ? cueOutcome.data : undefined
    const renderIssue = index >= 0 ? (this.getWorkerRendererState().renderIssues.get(index) ?? null) : null
    const warning = warningFromRenderIssue(renderIssue, { format: this.format, cueIndex: index })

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

    if (cueOutcome.status === 'pending') {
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

  protected prepareCueForOffscreen(_index: number): Promise<void> | null {
    return null
  }

  protected handleOffscreenRangeMiss(_index: number, _issue: string): Promise<boolean> | null {
    return null
  }

  protected onOffscreenPresentSuccess(_index: number): void {}

  private renderFrameWorkerOffscreen(time: number, index: number): RenderFrameOutcome {
    const state = this.getWorkerRendererState()
    if (!state.sessionId || !state.workerReady) {
      queueMicrotask(() => this.fallbackFromWorkerOffscreen('Worker session is not ready.'))
      return { status: 'pending', data: null, warning: null }
    }

    const request: QueuedOffscreenPresent = {
      time,
      index,
      token: this.getPresentationToken(),
      epoch: this.seekGeneration,
      sessionId: state.sessionId,
      canvasWidth: this.canvasPixelWidth,
      canvasHeight: this.canvasPixelHeight,
      displaySettings: { ...this.displaySettings }
    }

    if (this.offscreenPresentInFlight) {
      this.queuedOffscreenPresent = request
    } else {
      this.dispatchOffscreenPresent(request)
    }

    if (index < 0) {
      this.lastRenderedData = null
      return { status: 'cleared', data: null, warning: null }
    }

    return { status: 'pending', data: null, warning: null }
  }

  private dispatchOffscreenPresent(request: QueuedOffscreenPresent): void {
    const { time, index, token, epoch, sessionId, canvasWidth, canvasHeight, displaySettings } = request
    const startedAt = performance.now()
    this.offscreenPresentInFlight = true
    const prepPromise = index >= 0 ? this.prepareCueForOffscreen(index) : null

    const runPresent = () =>
      sendToWorker({
        type: 'presentOffscreen',
        sessionId,
        format: this.format,
        index,
        epoch,
        canvasWidth,
        canvasHeight,
        displaySettings
      })

    void (
      prepPromise ? prepPromise.then(() => (this.isCurrentPresentation(token) ? runPresent() : null)) : runPresent()
    )
      .then((response) => {
        if (!response || !this.isCurrentPresentation(token)) return
        if (response.type === 'offscreenPresented' && response.skipped) return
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
          const emitFailure = () => {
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
          }
          if (index >= 0 && (rawIssue === 'RANGE_MISSING' || rawIssue === 'RANGE_TRUNCATED')) {
            const recovery = this.handleOffscreenRangeMiss(index, rawIssue)
            if (recovery) {
              void recovery.then(
                (recovered) => {
                  if (!this.isCurrentPresentation(token)) return
                  if (!recovered) {
                    emitFailure()
                    return
                  }
                  this.lastRenderedIndex = FORCE_RENDER_INDEX
                  this.renderAtMediaTime(this.getCurrentSynchronizationTime() - this.timeOffset)
                },
                () => {
                  if (!this.isCurrentPresentation(token)) return
                  emitFailure()
                }
              )
              return
            }
          }
          emitFailure()
          return
        }

        if (response.status === 'cleared' || response.status === 'empty' || response.compositionCount === 0) {
          this.lastRenderedData = null
        }

        if (index >= 0) {
          this.onOffscreenPresentSuccess(index)
          this.setOffscreenFrameMetadata(index, {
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
      .finally(() => {
        this.offscreenPresentInFlight = false
        if (this.disposed || !this.useWorkerOffscreen || !this.queuedOffscreenPresent) return
        const next = this.queuedOffscreenPresent
        this.queuedOffscreenPresent = null
        if (this.isCurrentPresentation(next.token)) {
          this.dispatchOffscreenPresent(next)
        }
      })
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

  private renderFrameWebGPU(data: SubtitleData | undefined, index: number): void {
    if (!this.webgpuRenderer || !this.canvas) return

    if (index < 0 || !data || data.compositionData.length === 0) {
      this.webgpuRenderer.clear()
      this.lastRenderedData = null
      return
    }

    this.lastRenderedData = data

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

  private renderFrameCanvas2D(data: SubtitleData | undefined, index: number): void {
    if (!this.ctx || !this.canvas) return

    if (this.canvasNeedsFullClear) {
      this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height)
      this.canvasNeedsFullClear = false
      this.lastDirtyRect = null
    } else if (this.lastDirtyRect) {
      this.ctx.clearRect(
        this.lastDirtyRect.x,
        this.lastDirtyRect.y,
        this.lastDirtyRect.width,
        this.lastDirtyRect.height
      )
      this.lastDirtyRect = null
    }

    if (index < 0 || !data || data.compositionData.length === 0) {
      this.lastRenderedData = null
      return
    }

    this.lastRenderedData = data

    const layout = this.computeLayout(data)

    this.ctx.save()
    this.ctx.globalAlpha = layout.opacity

    if (!this.tempCanvas) {
      this.tempCanvas = document.createElement('canvas')
      this.tempCtx = this.tempCanvas.getContext('2d')
    }

    let dirtyMinX = Number.POSITIVE_INFINITY
    let dirtyMinY = Number.POSITIVE_INFINITY
    let dirtyMaxX = Number.NEGATIVE_INFINITY
    let dirtyMaxY = Number.NEGATIVE_INFINITY

    for (const comp of data.compositionData) {
      if (!this.tempCanvas || !this.tempCtx) continue

      const cw = comp.pixelData.width
      const ch = comp.pixelData.height
      if (cw <= 0 || ch <= 0) continue

      if (this.tempCanvas.width < cw) {
        this.tempCanvas.width = cw <= 1 ? cw : (cw + 255) & ~255
      }
      if (this.tempCanvas.height < ch) {
        this.tempCanvas.height = ch <= 1 ? ch : (ch + 255) & ~255
      }

      this.tempCtx.putImageData(comp.pixelData, 0, 0)

      // Clear up to a 2px transparent guard border when drawing a sub-rect of a larger scratch canvas
      // so scaled drawImage filtering (bilinear or bicubic) never bleeds stale pixels from prior cues.
      if (cw < this.tempCanvas.width && typeof this.tempCtx.clearRect === 'function') {
        const rightPad = Math.min(2, this.tempCanvas.width - cw)
        this.tempCtx.clearRect(cw, 0, rightPad, Math.min(ch + 2, this.tempCanvas.height))
      }
      if (ch < this.tempCanvas.height && typeof this.tempCtx.clearRect === 'function') {
        const bottomPad = Math.min(2, this.tempCanvas.height - ch)
        this.tempCtx.clearRect(0, ch, Math.min(cw + 2, this.tempCanvas.width), bottomPad)
      }

      const scaledWidth = cw * layout.scaleX
      const scaledHeight = ch * layout.scaleY
      const adjustedX = comp.x * layout.scaleX + layout.shiftX
      const adjustedY = comp.y * layout.scaleY + layout.shiftY

      this.ctx.drawImage(this.tempCanvas, 0, 0, cw, ch, adjustedX, adjustedY, scaledWidth, scaledHeight)

      const x0 = Math.min(adjustedX, adjustedX + scaledWidth)
      const y0 = Math.min(adjustedY, adjustedY + scaledHeight)
      const x1 = Math.max(adjustedX, adjustedX + scaledWidth)
      const y1 = Math.max(adjustedY, adjustedY + scaledHeight)
      if (x0 < dirtyMinX) dirtyMinX = x0
      if (y0 < dirtyMinY) dirtyMinY = y0
      if (x1 > dirtyMaxX) dirtyMaxX = x1
      if (y1 > dirtyMaxY) dirtyMaxY = y1
    }

    this.ctx.restore()

    if (dirtyMaxX > dirtyMinX && dirtyMaxY > dirtyMinY) {
      // Inflate by 4px on each edge to cover fractional DPR coordinates and multi-tap
      // resampling filter support, clamped strictly to canvas bounds.
      const cx = Math.max(0, Math.floor(dirtyMinX) - 4)
      const cy = Math.max(0, Math.floor(dirtyMinY) - 4)
      const cx2 = Math.min(this.canvas.width, Math.ceil(dirtyMaxX) + 4)
      const cy2 = Math.min(this.canvas.height, Math.ceil(dirtyMaxY) + 4)
      if (cx2 > cx && cy2 > cy) {
        this.lastDirtyRect = { x: cx, y: cy, width: cx2 - cx, height: cy2 - cy }
      }
    }
  }

  protected cleanupDisposedResources(): void {
    this.invalidatePresentation()
    this.seekGeneration++
    this.prefetchToken++
    this.queuedOffscreenPresent = null
    this.offscreenPresentInFlight = false
    this.urgentRenderInFlight = false
    this.cancelQueuedUrgentRender()
    this.subContent = undefined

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
    this.lastDirtyRect = null
    this.canvasNeedsFullClear = true
    this.canvasSizedOnce = false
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
    this.hasEmittedLoaded = false
  }

  /** Dispose of all resources. */
  dispose(): void {
    this.disposed = true
    this.lifecycle.abort()
    this.cleanupDisposedResources()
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
  private streamingLoadPartial = false
  private cachedTimestampsRef: Float64Array | null = null
  private cachedTimestampsLen = 0
  private cachedCueIndex = -1
  private cachedCueStartMs = 0
  private cachedCueEndMs = 0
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
      if (this.disposed) return

      if (this.subContent) {
        const data = new Uint8Array(this.subContent)
        this.emitLoadProgress('pgs', this.memoryProgress(data.byteLength), 0)
        await this.loadPgsBuffer(data)
        this.subContent = undefined
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      if (!this.subUrl) {
        await this.beginPgsPushSession()
        if (this.disposed) return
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
        if (this.disposed) return
        this.emitLoadProgress(
          'pgs',
          { loaded: data.byteLength, total: total ?? data.byteLength, ratio: 1, rangeSupported, strategy },
          0
        )
        await this.loadPgsBuffer(data)
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      await this.loadPgsStreaming(this.subUrl)
      if (this.disposed) return
      this.onLoaded?.()
    } catch (error) {
      if (this.disposed) return
      const resolvedError = normalizeSubtitleError(error, { format: 'pgs' })
      this.emitEvent({ type: 'error', format: 'pgs', error: resolvedError })
      this.onError?.(resolvedError)
    }
  }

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

    await initWasm()
    if (this.disposed) return
    await this.yieldToMain()
    if (this.disposed) return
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
      this.cancelSeekWork()
      this.cachedTimestampsRef = null
      this.cachedCueIndex = -1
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
        this.seekGeneration++
        this.prefetchToken++
      }
    })
  }

  private async loadPgsBuffer(data: Uint8Array): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        if (this.disposed) return
        this.emitWorkerState(true, false, this.state.sessionId)
        const transferableData = createTransferableBuffer(data, true)
        const loadResponse = await sendToWorker({
          type: 'loadPgs',
          sessionId: this.state.sessionId,
          data: transferableData
        })
        if (this.disposed) return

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
        } else {
          throw new Error(`Unexpected PGS worker response: ${loadResponse.type}`)
        }
      } catch (workerError) {
        if (this.disposed) return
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
    let workerFailed = false
    let indexedOnce = false
    let lastProgressLoaded = -1
    let lastProgressCues = -1
    this.streamingLoadPartial = true

    const emitProgressDedup = (progress: AssetFetchProgress, indexedCues: number): void => {
      if (progress.loaded < lastProgressLoaded) return
      if (progress.loaded === lastProgressLoaded && indexedCues === lastProgressCues) return
      lastProgressLoaded = progress.loaded
      lastProgressCues = indexedCues
      this.emitLoadProgress('pgs', progress, indexedCues)
    }

    const parserReadyPromise = (async (): Promise<void> => {
      if (this.state.useWorker) {
        try {
          this.state.sessionId = createWorkerSessionId()
          await getOrCreateWorker()
          if (this.disposed) return
          this.emitWorkerState(true, false, this.state.sessionId)
          const begin = await sendToWorker({ type: 'beginPgs', sessionId: this.state.sessionId })
          if (this.disposed) {
            this.releaseWorkerSession(this.state)
            return
          }
          if (begin.type === 'error') throw new Error(begin.message)
          usedWorker = true
        } catch (workerError) {
          if (this.disposed) return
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

      if (!usedWorker && !this.disposed) {
        await initWasm()
        if (this.disposed) return
        await this.yieldToMain()
        if (this.disposed) return
        this.pgsParser = new PgsParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
        this.pgsParser.reset()
      }
    })()

    try {
      const { byteLength, strategy, rangeSupported, total } = await fetchSubtitleAsset(
        url,
        this.fetchOptions(this.rangeRequests, undefined, {
          assemble: false,
          onReset: async () => {
            if (this.disposed) return
            await parserReadyPromise
            if (this.disposed) return
            indexedOnce = false
            this.cancelSeekWork()
            this.cachedTimestampsRef = null
            this.cachedCueIndex = -1
            this.state.timestamps = new Float64Array(0)
            this.state.frameCache.clear()
            this.state.renderIssues.clear()
            this.state.pendingRenders.clear()
            this.clearOffscreenFrameMetadata()
            this.lastRenderedIndex = FORCE_RENDER_INDEX
            this.lastRenderedTime = -1
            if (usedWorker && this.state.sessionId) {
              const resetRes = await sendToWorker({ type: 'resetPgs', sessionId: this.state.sessionId })
              if (resetRes.type === 'error') {
                workerFailed = true
                throw new Error(resetRes.message)
              }
            } else if (this.pgsParser) {
              this.pgsParser.reset()
            }
          }
        }),
        async (chunk, progress) => {
          if (chunk.byteLength === 0 || this.disposed) return

          await parserReadyPromise
          if (this.disposed) return

          if (usedWorker && this.state.sessionId) {
            const transferable = createTransferableBuffer(chunk, false)
            let response: Awaited<ReturnType<typeof sendToWorker>>
            try {
              response = await sendToWorker({
                type: 'appendPgs',
                sessionId: this.state.sessionId,
                data: transferable
              })
            } catch (err) {
              workerFailed = true
              throw err
            }
            if (this.disposed) return
            if (response.type === 'pgsProgress') {
              const timestamps = this.mergePgsTimestamps(response)
              if (response.added > 0 || !indexedOnce) {
                this.applyPgsIndexState(response.metadata, timestamps, true, true)
                indexedOnce = true
                if (this.isLoaded) {
                  this.activateProgressivePresentation()
                  if (this.hasStartedPresentation()) this.refreshStreamPresentation()
                }
              } else {
                this.state.timestamps = timestamps
                this.state.metadata = response.metadata
              }
            } else if (response.type === 'error') {
              workerFailed = true
              throw new Error(response.message)
            }
          } else if (this.pgsParser) {
            const added = this.pgsParser.feed(chunk)
            if (added > 0 || !indexedOnce) {
              const metadata = this.pgsParser.getMetadata()
              this.applyPgsIndexState(metadata, this.pgsParser.getTimestamps(), true, false)
              indexedOnce = true
              if (this.isLoaded) {
                this.activateProgressivePresentation()
                if (this.hasStartedPresentation()) this.refreshStreamPresentation()
              }
            }
          }

          emitProgressDedup(progress, this.state.timestamps.length)
        }
      )

      await parserReadyPromise
      if (this.disposed) return

      if (usedWorker && this.state.sessionId) {
        let finish: Awaited<ReturnType<typeof sendToWorker>>
        try {
          finish = await sendToWorker({ type: 'finishPgs', sessionId: this.state.sessionId })
        } catch (err) {
          workerFailed = true
          throw err
        }
        if (this.disposed) return
        if (finish.type === 'pgsProgress') {
          this.streamingLoadPartial = false
          this.cachedCueIndex = -1
          this.applyPgsIndexState(finish.metadata, finish.timestamps, false, true)
          this.state.workerReady = true
          this.isLoaded = true
          this.emitWorkerState(true, true, this.state.sessionId)
          if (this.hasStartedPresentation()) this.refreshStreamPresentation()
        } else if (finish.type === 'error') {
          workerFailed = true
          throw new Error(finish.message)
        }
      } else if (this.pgsParser) {
        this.pgsParser.finishFeed()
        this.streamingLoadPartial = false
        this.cachedCueIndex = -1
        const metadata = this.pgsParser.getMetadata()
        this.state.timestamps = this.pgsParser.getTimestamps()
        this.state.metadata = metadata
        this.isLoaded = true
        this.setParserMetadata(metadata)
        this.emitIndexed('pgs', metadata, false)
        if (metadata.cueCount === 0) {
          this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
        }
        if (this.hasStartedPresentation()) this.refreshStreamPresentation()
      }

      emitProgressDedup(
        {
          loaded: byteLength,
          total: total ?? byteLength,
          ratio: 1,
          rangeSupported,
          strategy: strategy as AssetFetchStrategy
        },
        this.state.timestamps.length
      )
    } catch (error) {
      this.streamingLoadPartial = false
      this.cachedCueIndex = -1
      await parserReadyPromise.catch(() => {})
      if (this.disposed) {
        if (usedWorker) this.releaseWorkerSession(this.state)
        throw error
      }
      if (workerFailed && usedWorker) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.resetProgressiveStateForFallback(true)
        this.releaseWorkerSession(this.state)
      } else if (usedWorker) {
        this.resetProgressiveStateForFallback(false)
        this.releaseWorkerSession(this.state)
      } else {
        this.resetProgressiveStateForFallback(false)
      }
      const isLimitError = error instanceof Error && /byte limit/.test(error.message)
      if (!workerFailed && (!this.rangeRequests || isLimitError)) {
        throw error
      }
      this.state.timestamps = new Float64Array(0)
      this.state.frameCache.clear()
      this.state.renderIssues.clear()
      this.state.pendingRenders.clear()
      this.pgsParser?.dispose()
      this.pgsParser = null
      this.emitWarning(
        createSubtitleWarning('RANGE_FALLBACK', 'Progressive PGS load failed; retrying with a full buffer fetch.', {
          format: 'pgs',
          details: { reason: error instanceof Error ? error.message : String(error) }
        })
      )
      const { data } = await fetchSubtitleAsset(url, this.fetchOptions(false, undefined, { assemble: true }))
      if (this.disposed) return
      await this.loadPgsBuffer(data)
      if (this.disposed) return
      if (this.hasStartedPresentation()) {
        await this.ensureWorkerOffscreenAttached()
        if (!this.disposed) this.refreshStreamPresentation()
      }
    } finally {
      this.streamingLoadPartial = false
    }
  }

  private async loadOnMainThread(data: Uint8Array): Promise<void> {
    await initWasm()
    if (this.disposed) return
    await this.yieldToMain()
    if (this.disposed) return

    this.pgsParser = new PgsParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })

    await new Promise<void>((resolve, reject) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        if (this.disposed || !this.pgsParser) {
          resolve()
          return
        }
        try {
          const count = this.pgsParser.load(data)
          this.state.timestamps = this.pgsParser.getTimestamps()
          this.state.metadata = this.pgsParser.getMetadata()
          this.isLoaded = true
          this.setParserMetadata(this.state.metadata)
          this.emitIndexed('pgs', this.state.metadata, false)
          if (count === 0) {
            this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
          }
          resolve()
        } catch (error) {
          reject(error)
        }
      })
    })
  }

  protected override getCueEndTime(index: number): number | null {
    if (index < 0 || index >= this.state.timestamps.length) return null
    return this.state.timestamps[index + 1] ?? this.state.timestamps[index] + 5000
  }

  protected getWorkerRendererState(): WorkerRendererState {
    return this.state
  }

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

  private readonly dispatchPgsWorkerRender: WorkerRenderDispatcher = async (index, epoch) => {
    const response = await sendToWorker({
      type: 'renderPgsAtIndex',
      sessionId: this.state.sessionId!,
      index,
      epoch
    })
    if (response.type === 'pgsFrame') {
      return {
        frame: response.frame ? convertFrameData(response.frame) : null,
        renderIssue: response.renderIssue?.trim() || null,
        skipped: response.skipped
      }
    }
    return { frame: null, renderIssue: null }
  }

  protected findCurrentIndex(time: number): number {
    const timestamps = this.state.timestamps
    const len = timestamps.length
    const timeMs = time * 1000

    if (len > 0) {
      if (this.streamingLoadPartial && timeMs >= timestamps[len - 1]) {
        return -1
      }
      if (this.cachedTimestampsRef === timestamps && this.cachedTimestampsLen === len && this.cachedCueIndex >= 0) {
        if (timeMs >= this.cachedCueStartMs && timeMs < this.cachedCueEndMs) {
          return this.cachedCueIndex
        }
        const nextIdx = this.cachedCueIndex + 1
        if (nextIdx < len && timeMs >= timestamps[nextIdx]) {
          const nextEnd = nextIdx + 1 < len ? timestamps[nextIdx + 1] : Number.POSITIVE_INFINITY
          if (timeMs < nextEnd) {
            this.cachedCueIndex = nextIdx
            this.cachedCueStartMs = timestamps[nextIdx]
            this.cachedCueEndMs = nextEnd
            return nextIdx
          }
        }
      } else if (timeMs < timestamps[0]) {
        return -1
      }
    }

    const index =
      this.state.useWorker && this.state.workerReady
        ? binarySearchTimestamp(timestamps, timeMs)
        : (this.pgsParser?.findIndexAtTimestamp(time) ?? -1)

    if (index >= 0 && index < len) {
      this.cachedTimestampsRef = timestamps
      this.cachedTimestampsLen = len
      this.cachedCueIndex = index
      this.cachedCueStartMs = timestamps[index]
      this.cachedCueEndMs = index + 1 < len ? timestamps[index + 1] : Number.POSITIVE_INFINITY
    } else {
      this.cachedCueIndex = -1
    }

    return index
  }

  protected getRenderOutcome(index: number): CueRenderOutcome {
    const cached = getCachedFrame(this.state, index)
    if (cached !== undefined) {
      return cached ? { status: 'ready', data: cached } : { status: 'empty' }
    }

    if (this.state.useWorker && this.state.workerReady) {
      this.requestUrgentWorkerRender(index, this.dispatchPgsWorkerRender)
      return { status: 'pending' }
    }

    const rendered = this.pgsParser?.renderAtIndex(index) ?? null
    setCachedFrame(this.state, index, rendered, this.pgsParser?.getLastRenderIssue() ?? null)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ? { status: 'ready', data: rendered } : { status: 'empty' }
  }

  protected buildCueMetadata(
    index: number,
    frameData?: SubtitleData | null,
    includeBounds = true
  ): SubtitleCueMetadata | null {
    if (this.pgsParser) {
      if (frameData !== undefined) {
        return this.pgsParser.getCueMetadata(index, frameData)
      }
      if (this.state.frameCache.has(index)) {
        return this.pgsParser.getCueMetadata(index, this.state.frameCache.get(index) ?? null)
      }
      return this.pgsParser.getCueMetadata(index, includeBounds ? undefined : { includeBounds: false })
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.state.timestamps[index + 1] ?? startTime + 5000
    const frame = frameData !== undefined ? frameData : (this.state.frameCache.get(index) ?? null)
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

  protected onSeek(): void {
    this.cancelSeekWork()
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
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
    const indices: number[] = []
    for (let index = safeStart; index <= safeEnd; index++) {
      indices.push(index)
    }
    await this.prefetchIndices(
      indices,
      (index) => {
        const rendered = this.pgsParser?.renderAtIndex(index) ?? null
        setCachedFrame(this.state, index, rendered, this.pgsParser?.getLastRenderIssue() ?? null)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      },
      this.dispatchPgsWorkerRender
    )
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    const indices = this.buildPrefetchOrder(currentIndex, before, after, this.state.timestamps.length)
    await this.prefetchIndices(
      indices,
      (index) => {
        const rendered = this.pgsParser?.renderAtIndex(index) ?? null
        setCachedFrame(this.state, index, rendered, this.pgsParser?.getLastRenderIssue() ?? null)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      },
      this.dispatchPgsWorkerRender
    )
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

  protected override cleanupDisposedResources(): void {
    super.cleanupDisposedResources()
    this.streamingLoadPartial = false
    this.cachedTimestampsRef = null
    this.cachedCueIndex = -1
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

  private cueEnds: Float64Array | null = null
  private cachedTimestampsRef: Float64Array | null = null
  private cachedCueEndsRef: Float64Array | null = null
  private cachedCueIndex = -1
  private cachedCueStartMs = 0
  private cachedCueEndMs = 0
  private cachedNextStartMs = Number.POSITIVE_INFINITY

  private onDemandActive = false
  private onDemandTotalBytes = 0
  private onDemandEtag: string | null = null
  private onDemandFilePositions: Float64Array | null = null
  private onDemandFetchedRanges: Array<{ start: number; end: number }> = []
  private onDemandInFlight: Array<{ start: number; end: number; promise: Promise<void> }> = []
  private onDemandFallbackPromise: Promise<void> | null = null
  private onDemandIdxData: string | null = null
  private onDemandBytesFetched = 0
  private offscreenRangeRetryStage = new Map<number, 'retried' | 'widened' | 'fallback'>()
  private _debandEnabled = true
  private debandEnabledConfigured = false
  private debandThreshold: number | null = null
  private debandRange: number | null = null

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
      if (this.disposed) return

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
        await this.loadVobSubBuffer(subData, this.idxContent, useMksSource)
        this.subContent = undefined
        this.idxContent = undefined
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      if (useMksSource) {
        await this.loadVobSubMksStreaming()
        this.subContent = undefined
        this.idxContent = undefined
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      await this.loadVobSubIdxSubStreaming()
      this.subContent = undefined
      this.idxContent = undefined
      if (this.disposed) return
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
    this.setParserMetadata(metadata, renderable)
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

  private createVobSubParser(): VobSubParserLowLevel {
    const parser = new VobSubParserLowLevel({
      debug: this.debug,
      onWarning: (warning) => this.emitWarning(warning)
    })
    this.applyDebandSettingsToParser(parser)
    return parser
  }

  private applyDebandSettingsToParser(parser: VobSubParserLowLevel): void {
    if (this.debandEnabledConfigured) {
      parser.setDebandEnabled(this._debandEnabled)
    }
    if (this.debandThreshold !== null) {
      parser.setDebandThreshold(this.debandThreshold)
    }
    if (this.debandRange !== null) {
      parser.setDebandRange(this.debandRange)
    }
  }

  private syncDebandSettingsToWorker(): void {
    if (!this.state.useWorker || !this.state.workerReady || !this.state.sessionId) return
    const sessionId = this.state.sessionId
    if (this.debandEnabledConfigured) {
      sendToWorker({ type: 'setVobSubDebandEnabled', sessionId, enabled: this._debandEnabled }).catch(() => {})
    }
    if (this.debandThreshold !== null) {
      sendToWorker({ type: 'setVobSubDebandThreshold', sessionId, threshold: this.debandThreshold }).catch(() => {})
    }
    if (this.debandRange !== null) {
      sendToWorker({ type: 'setVobSubDebandRange', sessionId, range: this.debandRange }).catch(() => {})
    }
  }

  private async loadVobSubBuffer(
    subData: Uint8Array,
    idxData: string | undefined,
    useMksSource: boolean
  ): Promise<void> {
    if (await this.ensureVobSubWorkerSession()) {
      if (this.disposed) return
      try {
        const transferableSubData = createTransferableBuffer(subData, true)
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
        if (this.disposed) return

        if (loadResponse.type === 'vobSubLoaded') {
          if (!useMksSource && idxData && loadResponse.count === 0) {
            throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
              format: 'vobsub'
            })
          }
          this.state.workerReady = true
          this.state.metadata = loadResponse.metadata
          this.state.timestamps = loadResponse.timestamps
          this.syncDebandSettingsToWorker()
          await this.loadCueTable()
          if (this.disposed) return
          this.isLoaded = true
          this.setParserMetadata(loadResponse.metadata)
          this.emitIndexed('vobsub', loadResponse.metadata, false)
          this.emitWorkerState(true, true, this.state.sessionId)
          return
        } else if (loadResponse.type === 'error') {
          throw new Error(loadResponse.message)
        } else {
          throw new Error(`Unexpected VobSub worker response: ${loadResponse.type}`)
        }
      } catch (workerError) {
        if (this.disposed) return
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
      await this.loadVobSubBuffer(new Uint8Array(this.subContent), undefined, true)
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
    if (this.disposed) return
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
    await this.loadVobSubBuffer(data, undefined, true)
  }

  private async loadVobSubIdxSubStreaming(): Promise<void> {
    if (!this.idxContent && !this.idxUrl) {
      throw createSubtitleDiagnosticError('MISSING_INPUT', 'No IDX content or URL provided.', { format: 'vobsub' })
    }
    if (!this.subContent && !this.subUrl) {
      throw createSubtitleDiagnosticError('MISSING_INPUT', 'No SUB content or URL provided.', { format: 'vobsub' })
    }

    const parallelAbort = new AbortController()
    const onDisposeAbort = () => parallelAbort.abort(this.lifecycle.signal.reason)
    if (this.lifecycle.signal.aborted) {
      parallelAbort.abort(this.lifecycle.signal.reason)
    } else {
      this.lifecycle.signal.addEventListener('abort', onDisposeAbort, { once: true })
    }

    const canProbeRange = Boolean(!this.subContent && this.subUrl && this.allowRangeResume && this.streamingLoad)

    try {
      const idxPromise = this.idxContent
        ? Promise.resolve(this.idxContent)
        : fetchSubtitleText(
            this.idxUrl!,
            this.fetchOptions(false, (progress) => this.emitLoadProgress('vobsub', progress, 0), {
              signal: parallelAbort.signal
            })
          )

      const workerSessionPromise = this.ensureVobSubWorkerSession()

      const probePromise: Promise<RangeProbeResult | null> = canProbeRange
        ? probeRangeSupport(this.subUrl!, this.fetchOptions(true, undefined, { signal: parallelAbort.signal })).catch(
            () => null
          )
        : Promise.resolve(null)

      const parallelSubPromise = canProbeRange
        ? null
        : this.subContent
          ? Promise.resolve({
              data: new Uint8Array(this.subContent),
              total: this.subContent.byteLength,
              rangeSupported: false,
              strategy: 'memory' as AssetFetchStrategy
            })
          : fetchSubtitleAsset(
              this.subUrl!,
              this.fetchOptions(
                false,
                (progress) => this.emitLoadProgress('vobsub', progress, this.state.timestamps.length),
                { signal: parallelAbort.signal }
              )
            )
      // Prevent unhandled rejections if idxPromise or worker setup throws before parallelSubPromise is awaited.
      parallelSubPromise?.catch(() => {})

      const idxData = await idxPromise
      if (this.disposed) return
      this.onDemandIdxData = idxData

      let filePositions: Float64Array = new Float64Array(0)
      let usedWorker = await workerSessionPromise
      if (this.disposed) return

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
            this.syncDebandSettingsToWorker()
            this.emitWorkerState(true, true, this.state.sessionId)
          } else if (idxResponse.type === 'error') {
            throw new Error(idxResponse.message)
          } else {
            throw new Error(`Unexpected VobSub worker response: ${idxResponse.type}`)
          }
        } catch (error) {
          if (this.disposed) return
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
        await initWasm()
        if (this.disposed) return
        await this.yieldToMain()
        if (this.disposed) return
        this.vobsubParser = this.createVobSubParser()
        this.vobsubParser.loadFromIdx(idxData)
        filePositions = this.vobsubParser.getCueFilePositions()
        this.applyVobSubIndexState(
          this.vobsubParser.getMetadata(),
          this.vobsubParser.getTimestamps(),
          true,
          false,
          false
        )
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
        this.cachedTimestampsRef = null
        this.cachedCueEndsRef = null
        this.cachedCueIndex = -1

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

        const initialIndex = this.findCurrentIndex(this.video.currentTime + this.timeOffset)
        if (initialIndex >= 0) {
          void this.ensureOnDemandCueLoaded(initialIndex, false).catch(() => {})
        }
        return
      }

      const preferRangeForFull = probe !== null ? this.rangeRequests && probe.supportsRange : false
      const fetched = parallelSubPromise
        ? await parallelSubPromise
        : await fetchSubtitleAsset(
            this.subUrl!,
            this.fetchOptions(
              preferRangeForFull,
              (progress) => this.emitLoadProgress('vobsub', progress, this.state.timestamps.length),
              { signal: parallelAbort.signal }
            )
          )
      if (this.disposed) return
      const subData = fetched.data
      if (this.subContent) {
        this.emitLoadProgress('vobsub', this.memoryProgress(subData.byteLength), this.state.timestamps.length)
      } else {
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
        if (this.disposed) return
        if (attachResponse.type === 'vobSubProgress') {
          this.state.workerReady = true
          this.state.metadata = attachResponse.metadata
          this.state.timestamps = attachResponse.timestamps
          await this.loadCueTable()
          if (this.disposed) return
          this.isLoaded = true
          this.setParserMetadata(attachResponse.metadata)
          this.emitIndexed('vobsub', attachResponse.metadata, false)
          return
        } else if (attachResponse.type === 'error') {
          throw new Error(attachResponse.message)
        } else {
          throw new Error(`Unexpected VobSub worker response: ${attachResponse.type}`)
        }
      }

      if (!this.vobsubParser) {
        await initWasm()
        if (this.disposed) return
        this.vobsubParser = this.createVobSubParser()
        this.vobsubParser.loadFromIdx(idxData)
      }
      this.vobsubParser.attachSubData(subData)
      const metadata = this.vobsubParser.getMetadata()
      this.state.timestamps = this.vobsubParser.getTimestamps()
      this.state.metadata = metadata
      this.isLoaded = true
      this.setParserMetadata(metadata)
      this.emitIndexed('vobsub', metadata, false)
    } catch (error) {
      parallelAbort.abort(error)
      throw error
    } finally {
      this.lifecycle.signal.removeEventListener('abort', onDisposeAbort)
    }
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
      this.untrackByteSpan(cueSpan.start, cueSpan.end)
    }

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
          if (resp.refinedIndices.length > 0) {
            this.cachedCueIndex = -1
          }
        }
      } else if (this.vobsubParser) {
        this.vobsubParser.addSubRange(receivedStart, fetchResult.data)
        if (this.cueEnds) {
          let refinedAny = false
          for (let i = win.cueStartIndex; i <= win.cueEndIndex && i < this.cueEnds.length; i++) {
            if (this.vobsubParser.hasSubRangeForCue(i)) {
              const endTime = this.vobsubParser.getCueEndTime(i)
              if (Number.isFinite(endTime) && endTime >= 0) {
                this.cueEnds[i] = endTime
                refinedAny = true
              }
            }
          }
          if (refinedAny) {
            this.cachedCueIndex = -1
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
        this.offscreenRangeRetryStage.clear()
        await this.loadCueTable()
      } else {
        if (!this.vobsubParser && this.onDemandIdxData) {
          this.vobsubParser = this.createVobSubParser()
          this.vobsubParser.loadFromIdx(this.onDemandIdxData)
        }
        this.vobsubParser?.attachSubData(subData)
        this.onDemandActive = false
        this.onDemandFetchedRanges = []
        this.onDemandInFlight = []
        this.offscreenRangeRetryStage.clear()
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
      this.lastRenderedIndex = FORCE_RENDER_INDEX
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
    const stage = this.offscreenRangeRetryStage.get(index)
    if (issue === 'RANGE_TRUNCATED') {
      if (stage === 'fallback') return null
      if (stage === 'widened') {
        this.offscreenRangeRetryStage.set(index, 'fallback')
        return this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window').then(
          () => !this.disposed && !this.onDemandActive,
          () => false
        )
      }
      this.offscreenRangeRetryStage.set(index, 'widened')
      const span = this.getCueByteSpan(index, false)
      if (span) this.untrackByteSpan(span.start, span.end)
      return this.ensureOnDemandCueLoaded(index, true).then(
        () => !this.disposed,
        () => false
      )
    }
    if (stage !== undefined) return null
    this.offscreenRangeRetryStage.set(index, 'retried')
    const span = this.getCueByteSpan(index, false)
    if (span) this.untrackByteSpan(span.start, span.end)
    return this.ensureOnDemandCueLoaded(index, false).then(
      () => !this.disposed,
      () => false
    )
  }

  protected override onOffscreenPresentSuccess(index: number): void {
    this.offscreenRangeRetryStage.delete(index)
  }

  private async loadOnMainThread(subData: Uint8Array, idxData?: string, useMksSource: boolean = false): Promise<void> {
    await initWasm()
    if (this.disposed) return
    await this.yieldToMain()
    if (this.disposed) return

    this.vobsubParser = this.createVobSubParser()

    await new Promise<void>((resolve, reject) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        if (this.disposed || !this.vobsubParser) {
          resolve()
          return
        }
        try {
          if (useMksSource) {
            this.vobsubParser.loadFromMks(subData)
          } else if (idxData) {
            this.vobsubParser.loadFromData(idxData, subData)
          } else {
            this.vobsubParser.loadFromSubOnly(subData)
          }
          this.state.timestamps = this.vobsubParser.getTimestamps()
          this.state.metadata = this.vobsubParser.getMetadata()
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

  private readonly dispatchVobSubWorkerRender: WorkerRenderDispatcher = async (index, epoch) => {
    if (this.onDemandActive) {
      await this.ensureOnDemandCueLoaded(index, false)
      if (this.disposed) return { frame: null, renderIssue: null }
    }

    let response = await sendToWorker({
      type: 'renderVobSubAtIndex',
      sessionId: this.state.sessionId!,
      index,
      epoch
    })

    if (
      !this.disposed &&
      this.onDemandActive &&
      response.type === 'vobSubFrame' &&
      !response.skipped &&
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
        index,
        epoch
      })
      if (
        !this.disposed &&
        this.onDemandActive &&
        response.type === 'vobSubFrame' &&
        !response.skipped &&
        !response.frame &&
        response.renderIssue === 'RANGE_TRUNCATED'
      ) {
        await this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window')
        if (this.disposed) return { frame: null, renderIssue: null }
        response = await sendToWorker({
          type: 'renderVobSubAtIndex',
          sessionId: this.state.sessionId!,
          index,
          epoch
        })
      }
    }

    if (response.type === 'vobSubFrame') {
      return {
        frame: response.frame ? convertFrameData(response.frame) : null,
        renderIssue: response.renderIssue?.trim() || null,
        skipped: response.skipped
      }
    }
    return { frame: null, renderIssue: null }
  }

  private findIndexInCueTable(time: number): number {
    const starts = this.state.timestamps
    const ends = this.cueEnds
    const len = starts.length
    if (!ends || len === 0) return -1

    const timeMs = Math.max(0, Math.floor(time * 1000))
    if (this.cachedTimestampsRef === starts && this.cachedCueEndsRef === ends && this.cachedCueIndex >= 0) {
      if (timeMs >= this.cachedCueStartMs && timeMs < this.cachedCueEndMs) {
        return this.cachedCueIndex
      }
      if (timeMs >= this.cachedCueEndMs && timeMs < this.cachedNextStartMs) {
        return -1
      }
    }

    let low = 0
    let high = len
    while (low < high) {
      const mid = low + ((high - low) >> 1)
      if (starts[mid] <= timeMs) low = mid + 1
      else high = mid
    }
    const index = low > 0 ? low - 1 : 0
    const nextStart = index + 1 < len ? starts[index + 1] : Number.POSITIVE_INFINITY
    const effectiveEnd = Math.min(ends[index], nextStart)
    this.cachedTimestampsRef = starts
    this.cachedCueEndsRef = ends
    this.cachedCueIndex = index
    this.cachedCueStartMs = starts[index]
    this.cachedCueEndMs = effectiveEnd
    this.cachedNextStartMs = nextStart

    if (timeMs < starts[index] || timeMs >= ends[index]) return -1
    return index
  }

  private async loadCueTable(): Promise<void> {
    const starts = this.state.timestamps
    let ends: Float64Array | null = null
    try {
      const response = await sendToWorker({ type: 'getVobSubTimestamps', sessionId: this.state.sessionId! })
      const received = (response as { endTimestamps?: Float64Array }).endTimestamps
      if (received && received.length === starts.length) ends = received
    } catch {}
    if (this.disposed) return
    if (!ends) {
      ends = new Float64Array(starts.length)
      for (let i = 0; i < starts.length; i++) ends[i] = starts[i + 1] ?? starts[i] + 5000
    }
    this.cueEnds = ends
    this.cachedTimestampsRef = null
    this.cachedCueEndsRef = null
    this.cachedCueIndex = -1
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.renderPausedFrame()
  }

  protected getRenderOutcome(index: number): CueRenderOutcome {
    const cached = getCachedFrame(this.state, index)
    if (cached !== undefined) {
      return cached ? { status: 'ready', data: cached } : { status: 'empty' }
    }

    if (this.state.useWorker && this.state.workerReady) {
      this.requestUrgentWorkerRender(index, this.dispatchVobSubWorkerRender)
      return { status: 'pending' }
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
      return { status: 'pending' }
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
      return { status: 'pending' }
    }
    setCachedFrame(this.state, index, rendered, renderIssue)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ? { status: 'ready', data: rendered } : { status: 'empty' }
  }

  private async retryOnDemandMainThreadCue(
    index: number,
    initialIssue: string,
    shouldCancel?: () => boolean
  ): Promise<{ frame: SubtitleData | null; renderIssue: string | null }> {
    const span = this.getCueByteSpan(index, false)
    if (span) this.untrackByteSpan(span.start, span.end)
    await this.ensureOnDemandCueLoaded(index, initialIssue === 'RANGE_TRUNCATED')
    if (this.disposed || !this.vobsubParser || shouldCancel?.()) return { frame: null, renderIssue: null }
    let frame = this.vobsubParser.renderAtIndex(index) ?? null
    let renderIssue = this.vobsubParser.getLastRenderIssue()
    if (!frame && this.onDemandActive && renderIssue === 'RANGE_TRUNCATED') {
      await this.fallbackToFullSubDownload('Truncated VobSub packet exceeded single-cue range window')
      if (this.disposed || !this.vobsubParser || shouldCancel?.()) return { frame: null, renderIssue: null }
      frame = this.vobsubParser.renderAtIndex(index) ?? null
      renderIssue = this.vobsubParser.getLastRenderIssue()
    }
    return { frame, renderIssue }
  }

  protected buildCueMetadata(
    index: number,
    frameData?: SubtitleData | null,
    includeBounds = true
  ): SubtitleCueMetadata | null {
    if (this.vobsubParser) {
      if (frameData !== undefined) {
        return this.vobsubParser.getCueMetadata(index, frameData)
      }
      if (this.state.frameCache.has(index)) {
        return this.vobsubParser.getCueMetadata(index, this.state.frameCache.get(index) ?? null)
      }
      if (!includeBounds || (this.onDemandActive && !this.vobsubParser.hasSubRangeForCue(index))) {
        return this.vobsubParser.getCueMetadata(index, { includeBounds: false })
      }
      return this.vobsubParser.getCueMetadata(index, undefined)
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.cueEnds?.[index] ?? this.state.timestamps[index + 1] ?? startTime + 5000
    const frame = frameData !== undefined ? frameData : (this.state.frameCache.get(index) ?? null)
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

  protected onSeek(): void {
    this.cancelSeekWork()
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.offscreenRangeRetryStage.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    if (this.state.useWorker && this.state.workerReady) {
      sendToWorker({ type: 'clearVobSubCache', sessionId: this.state.sessionId! }).catch(() => {})
    }
    this.vobsubParser?.clearCache()
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  private async prefetchVobSubIndices(indices: number[]): Promise<void> {
    if (this.onDemandActive && (!this.state.useWorker || !this.state.workerReady)) {
      const token = ++this.prefetchToken
      const generation = this.seekGeneration
      const isCancelled = () => this.disposed || token !== this.prefetchToken || generation !== this.seekGeneration
      for (const index of indices) {
        if (isCancelled()) return
        if (this.state.frameCache.has(index)) continue
        await this.ensureOnDemandCueLoaded(index, false)
        if (isCancelled()) return
        let rendered = this.vobsubParser?.renderAtIndex(index) ?? null
        let renderIssue = this.vobsubParser?.getLastRenderIssue() ?? null
        if (
          !rendered &&
          this.onDemandActive &&
          (renderIssue === 'RANGE_MISSING' || renderIssue === 'RANGE_TRUNCATED')
        ) {
          const retried = await this.retryOnDemandMainThreadCue(index, renderIssue, isCancelled)
          if (isCancelled()) return
          rendered = retried.frame
          renderIssue = retried.renderIssue
        }
        if (
          !rendered &&
          this.onDemandActive &&
          (renderIssue === 'RANGE_MISSING' || renderIssue === 'RANGE_TRUNCATED')
        ) {
          continue
        }
        setCachedFrame(this.state, index, rendered, renderIssue)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      }
      return
    }
    await this.prefetchIndices(
      indices,
      (index) => {
        const rendered = this.vobsubParser?.renderAtIndex(index) ?? null
        setCachedFrame(this.state, index, rendered, this.vobsubParser?.getLastRenderIssue() ?? null)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      },
      this.dispatchVobSubWorkerRender
    )
  }

  async prefetchRange(startIndex: number, endIndex: number): Promise<void> {
    const safeStart = Math.max(0, Math.min(startIndex, endIndex))
    const safeEnd = Math.min(Math.max(startIndex, endIndex), this.state.timestamps.length - 1)
    const indices: number[] = []
    for (let index = safeStart; index <= safeEnd; index++) {
      indices.push(index)
    }
    await this.prefetchVobSubIndices(indices)
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    const indices = this.buildPrefetchOrder(currentIndex, before, after, this.state.timestamps.length)
    await this.prefetchVobSubIndices(indices)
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
    const normalized = Boolean(enabled)
    this._debandEnabled = normalized
    this.debandEnabledConfigured = true
    if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
      sendToWorker({ type: 'setVobSubDebandEnabled', sessionId: this.state.sessionId, enabled: normalized }).catch(
        () => {}
      )
    }
    this.vobsubParser?.setDebandEnabled(normalized)
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Set debanding threshold (0-255, default: 64) */
  setDebandThreshold(threshold: number): void {
    this.debandThreshold = threshold
    if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
      sendToWorker({ type: 'setVobSubDebandThreshold', sessionId: this.state.sessionId, threshold }).catch(() => {})
    }
    this.vobsubParser?.setDebandThreshold(threshold)
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Set debanding sample range in pixels (1-64, default: 15) */
  setDebandRange(range: number): void {
    this.debandRange = range
    if (this.state.useWorker && this.state.workerReady && this.state.sessionId) {
      sendToWorker({ type: 'setVobSubDebandRange', sessionId: this.state.sessionId, range }).catch(() => {})
    }
    this.vobsubParser?.setDebandRange(range)
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    this.renderPausedFrame()
  }

  /** Check if debanding is enabled */
  get debandEnabled(): boolean {
    return this.vobsubParser ? this.vobsubParser.debandEnabled : this._debandEnabled
  }

  protected override cleanupDisposedResources(): void {
    super.cleanupDisposedResources()
    this.idxContent = undefined
    this.cueEnds = null
    this.cachedTimestampsRef = null
    this.cachedCueEndsRef = null
    this.cachedCueIndex = -1
    this.onDemandActive = false
    this.onDemandTotalBytes = 0
    this.onDemandEtag = null
    this.onDemandFilePositions = null
    this.onDemandFetchedRanges = []
    this.onDemandInFlight = []
    this.onDemandFallbackPromise = null
    this.onDemandIdxData = null
    this.onDemandBytesFetched = 0
    this.offscreenRangeRetryStage.clear()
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
  private streamingLoadPartial = false
  private cachedTimestampsRef: Float64Array | null = null
  private cachedEndTimestampsRef: Float64Array | null = null
  private cachedTimestampsLen = 0
  private cachedCueIndex = -1
  private cachedCueStartMs = 0
  private cachedCueEndMs = 0
  private cachedNextStartMs = Number.POSITIVE_INFINITY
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
      if (this.disposed) return

      if (this.subContent) {
        const data = new Uint8Array(this.subContent)
        this.emitLoadProgress('dvb', this.memoryProgress(data.byteLength), 0)
        await this.loadDvbBuffer(data)
        this.subContent = undefined
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      if (!this.subUrl) {
        await this.beginDvbPushSession()
        if (this.disposed) return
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
        if (this.disposed) return
        this.emitLoadProgress(
          'dvb',
          { loaded: data.byteLength, total: total ?? data.byteLength, ratio: 1, rangeSupported, strategy },
          0
        )
        await this.loadDvbBuffer(data)
        if (this.disposed) return
        this.onLoaded?.()
        return
      }

      await this.loadDvbStreaming(this.subUrl)
      if (this.disposed) return
      this.onLoaded?.()
    } catch (error) {
      if (this.disposed) return
      const resolvedError = normalizeSubtitleError(error, { format: 'dvb' })
      this.emitEvent({ type: 'error', format: 'dvb', error: resolvedError })
      this.onError?.(resolvedError)
    }
  }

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

    await initWasm()
    if (this.disposed) return
    await this.yieldToMain()
    if (this.disposed) return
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
      this.cancelSeekWork()
      this.cachedTimestampsRef = null
      this.cachedEndTimestampsRef = null
      this.cachedCueIndex = -1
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
        this.seekGeneration++
        this.prefetchToken++
      }
    })
  }

  private async loadDvbBuffer(data: Uint8Array): Promise<void> {
    if (this.state.useWorker) {
      try {
        this.state.sessionId = createWorkerSessionId()
        await getOrCreateWorker()
        if (this.disposed) return
        this.emitWorkerState(true, false, this.state.sessionId)
        const transferableData = createTransferableBuffer(data, true)
        const loadResponse = await sendToWorker({
          type: 'loadDvb',
          sessionId: this.state.sessionId,
          data: transferableData
        })
        if (this.disposed) return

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
        } else {
          throw new Error(`Unexpected DVB worker response: ${loadResponse.type}`)
        }
      } catch (workerError) {
        if (this.disposed) return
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
    let workerFailed = false
    let indexedOnce = false
    let lastProgressLoaded = -1
    let lastProgressCues = -1
    this.streamingLoadPartial = true

    const emitProgressDedup = (progress: AssetFetchProgress, indexedCues: number): void => {
      if (progress.loaded < lastProgressLoaded) return
      if (progress.loaded === lastProgressLoaded && indexedCues === lastProgressCues) return
      lastProgressLoaded = progress.loaded
      lastProgressCues = indexedCues
      this.emitLoadProgress('dvb', progress, indexedCues)
    }

    const parserReadyPromise = (async (): Promise<void> => {
      if (this.state.useWorker) {
        try {
          this.state.sessionId = createWorkerSessionId()
          await getOrCreateWorker()
          if (this.disposed) return
          this.emitWorkerState(true, false, this.state.sessionId)
          const begin = await sendToWorker({ type: 'beginDvb', sessionId: this.state.sessionId })
          if (this.disposed) {
            this.releaseWorkerSession(this.state)
            return
          }
          if (begin.type === 'error') throw new Error(begin.message)
          usedWorker = true
        } catch (workerError) {
          if (this.disposed) return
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

      if (!usedWorker && !this.disposed) {
        await initWasm()
        if (this.disposed) return
        await this.yieldToMain()
        if (this.disposed) return
        this.dvbParser = new DvbParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })
        this.dvbParser.reset()
      }
    })()

    try {
      const { byteLength, strategy, rangeSupported, total } = await fetchSubtitleAsset(
        url,
        this.fetchOptions(this.rangeRequests, undefined, {
          assemble: false,
          onReset: async () => {
            if (this.disposed) return
            await parserReadyPromise
            if (this.disposed) return
            indexedOnce = false
            this.cancelSeekWork()
            this.cachedTimestampsRef = null
            this.cachedEndTimestampsRef = null
            this.cachedCueIndex = -1
            this.state.timestamps = new Float64Array(0)
            this.endTimestamps = new Float64Array(0)
            this.state.frameCache.clear()
            this.state.renderIssues.clear()
            this.state.pendingRenders.clear()
            this.clearOffscreenFrameMetadata()
            this.lastRenderedIndex = FORCE_RENDER_INDEX
            this.lastRenderedTime = -1
            if (usedWorker && this.state.sessionId) {
              const resetRes = await sendToWorker({ type: 'resetDvb', sessionId: this.state.sessionId })
              if (resetRes.type === 'error') {
                workerFailed = true
                throw new Error(resetRes.message)
              }
            } else if (this.dvbParser) {
              this.dvbParser.reset()
            }
          }
        }),
        async (chunk, progress) => {
          if (chunk.byteLength === 0 || this.disposed) return

          await parserReadyPromise
          if (this.disposed) return

          if (usedWorker && this.state.sessionId) {
            const transferable = createTransferableBuffer(chunk, false)
            let response: Awaited<ReturnType<typeof sendToWorker>>
            try {
              response = await sendToWorker({
                type: 'appendDvb',
                sessionId: this.state.sessionId,
                data: transferable
              })
            } catch (err) {
              workerFailed = true
              throw err
            }
            if (this.disposed) return
            if (response.type === 'dvbProgress') {
              const { timestamps, endTimestamps } = this.mergeDvbTimestamps(response)
              if (response.added > 0 || !indexedOnce) {
                this.applyDvbIndexState(response.metadata, timestamps, endTimestamps, true, true)
                indexedOnce = true
                if (this.isLoaded) {
                  this.activateProgressivePresentation()
                  if (this.hasStartedPresentation()) this.refreshStreamPresentation()
                }
              } else {
                this.state.timestamps = timestamps
                this.endTimestamps = endTimestamps
                this.state.metadata = response.metadata
              }
            } else if (response.type === 'error') {
              workerFailed = true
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
              if (this.isLoaded) {
                this.activateProgressivePresentation()
                if (this.hasStartedPresentation()) this.refreshStreamPresentation()
              }
            }
          }

          emitProgressDedup(progress, this.state.timestamps.length)
        }
      )

      await parserReadyPromise
      if (this.disposed) return

      if (usedWorker && this.state.sessionId) {
        let finish: Awaited<ReturnType<typeof sendToWorker>>
        try {
          finish = await sendToWorker({ type: 'finishDvb', sessionId: this.state.sessionId })
        } catch (err) {
          workerFailed = true
          throw err
        }
        if (this.disposed) return
        if (finish.type === 'dvbProgress') {
          this.streamingLoadPartial = false
          this.cachedCueIndex = -1
          this.applyDvbIndexState(finish.metadata, finish.timestamps, finish.endTimestamps, false, true)
          this.state.workerReady = true
          this.isLoaded = true
          this.emitWorkerState(true, true, this.state.sessionId)
          if (this.hasStartedPresentation()) this.refreshStreamPresentation()
        } else if (finish.type === 'error') {
          workerFailed = true
          throw new Error(finish.message)
        }
      } else if (this.dvbParser) {
        this.dvbParser.finishFeed()
        this.streamingLoadPartial = false
        this.cachedCueIndex = -1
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
        if (this.hasStartedPresentation()) this.refreshStreamPresentation()
      }

      emitProgressDedup(
        {
          loaded: byteLength,
          total: total ?? byteLength,
          ratio: 1,
          rangeSupported,
          strategy: strategy as AssetFetchStrategy
        },
        this.state.timestamps.length
      )
    } catch (error) {
      this.streamingLoadPartial = false
      this.cachedCueIndex = -1
      await parserReadyPromise.catch(() => {})
      if (this.disposed) {
        if (usedWorker) this.releaseWorkerSession(this.state)
        throw error
      }
      if (workerFailed && usedWorker) {
        this.state.useWorker = false
        this.emitWorkerState(false, false, this.state.sessionId, true)
        this.resetProgressiveStateForFallback(true)
        this.releaseWorkerSession(this.state)
      } else if (usedWorker) {
        this.resetProgressiveStateForFallback(false)
        this.releaseWorkerSession(this.state)
      } else {
        this.resetProgressiveStateForFallback(false)
      }
      const isLimitError = error instanceof Error && /byte limit/.test(error.message)
      if (!workerFailed && (!this.rangeRequests || isLimitError)) {
        throw error
      }
      this.state.timestamps = new Float64Array(0)
      this.endTimestamps = new Float64Array(0)
      this.state.frameCache.clear()
      this.state.renderIssues.clear()
      this.state.pendingRenders.clear()
      this.dvbParser?.dispose()
      this.dvbParser = null
      this.emitWarning(
        createSubtitleWarning('RANGE_FALLBACK', 'Progressive DVB load failed; retrying with a full buffer fetch.', {
          format: 'dvb',
          details: { reason: error instanceof Error ? error.message : String(error) }
        })
      )
      const { data } = await fetchSubtitleAsset(url, this.fetchOptions(false, undefined, { assemble: true }))
      if (this.disposed) return
      await this.loadDvbBuffer(data)
      if (this.disposed) return
      if (this.hasStartedPresentation()) {
        await this.ensureWorkerOffscreenAttached()
        if (!this.disposed) this.refreshStreamPresentation()
      }
    } finally {
      this.streamingLoadPartial = false
    }
  }

  private async loadOnMainThread(data: Uint8Array): Promise<void> {
    await initWasm()
    if (this.disposed) return
    await this.yieldToMain()
    if (this.disposed) return

    this.dvbParser = new DvbParser({ debug: this.debug, onWarning: (warning) => this.emitWarning(warning) })

    await new Promise<void>((resolve, reject) => {
      const scheduleTask =
        typeof requestIdleCallback !== 'undefined'
          ? (cb: () => void) => requestIdleCallback(() => cb(), { timeout: 1000 })
          : (cb: () => void) => setTimeout(cb, 0)

      scheduleTask(() => {
        if (this.disposed || !this.dvbParser) {
          resolve()
          return
        }
        try {
          const count = this.dvbParser.load(data)
          this.state.timestamps = this.dvbParser.getTimestamps()
          this.endTimestamps = this.dvbParser.getEndTimestamps()
          this.state.metadata = this.dvbParser.getMetadata()
          this.isLoaded = true
          this.setParserMetadata(this.state.metadata)
          this.emitIndexed('dvb', this.state.metadata, false)
          if (count === 0) {
            this.state.renderIssues.set(-1, 'INVALID_SUBTITLE_DATA')
          }
          resolve()
        } catch (error) {
          reject(error)
        }
      })
    })
  }

  protected override getCueEndTime(index: number): number | null {
    if (index < 0 || index >= this.endTimestamps.length) return null
    return this.endTimestamps[index] ?? null
  }

  protected getWorkerRendererState(): WorkerRendererState {
    return this.state
  }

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

  private readonly dispatchDvbWorkerRender: WorkerRenderDispatcher = async (index, epoch) => {
    const response = await sendToWorker({
      type: 'renderDvbAtIndex',
      sessionId: this.state.sessionId!,
      index,
      epoch
    })
    if (response.type === 'dvbFrame') {
      return {
        frame: response.frame ? convertFrameData(response.frame) : null,
        renderIssue: response.renderIssue?.trim() || null,
        skipped: response.skipped
      }
    }
    return { frame: null, renderIssue: null }
  }

  protected findCurrentIndex(time: number): number {
    const timestamps = this.state.timestamps
    const ends = this.endTimestamps
    const len = timestamps.length
    const timeMs = time * 1000

    if (len > 0 && this.streamingLoadPartial && timeMs >= timestamps[len - 1]) {
      return -1
    }

    if (len > 0 && ends.length === len) {
      if (
        this.cachedTimestampsRef === timestamps &&
        this.cachedEndTimestampsRef === ends &&
        this.cachedTimestampsLen === len &&
        this.cachedCueIndex >= 0
      ) {
        if (timeMs >= this.cachedCueStartMs && timeMs < this.cachedCueEndMs) {
          return this.cachedCueIndex
        }
        if (timeMs >= this.cachedCueEndMs && timeMs < this.cachedNextStartMs) {
          return -1
        }
      } else if (timeMs < timestamps[0]) {
        return -1
      }
    }

    let rawIndex: number
    let activeIndex: number
    if (this.state.useWorker && this.state.workerReady) {
      rawIndex = binarySearchTimestamp(timestamps, timeMs)
      activeIndex = rawIndex >= 0 && timeMs < (ends[rawIndex] ?? timestamps[rawIndex]) ? rawIndex : -1
    } else {
      activeIndex = this.dvbParser?.findIndexAtTimestamp(time) ?? -1
      rawIndex = activeIndex
    }

    if (rawIndex >= 0 && rawIndex < len && ends.length === len) {
      const nextStart = rawIndex + 1 < len ? timestamps[rawIndex + 1] : Number.POSITIVE_INFINITY
      this.cachedTimestampsRef = timestamps
      this.cachedEndTimestampsRef = ends
      this.cachedTimestampsLen = len
      this.cachedCueIndex = rawIndex
      this.cachedCueStartMs = timestamps[rawIndex]
      this.cachedCueEndMs = Math.min(ends[rawIndex] ?? timestamps[rawIndex], nextStart)
      this.cachedNextStartMs = nextStart
    } else {
      this.cachedCueIndex = -1
    }

    return activeIndex
  }

  protected getRenderOutcome(index: number): CueRenderOutcome {
    const cached = getCachedFrame(this.state, index)
    if (cached !== undefined) {
      return cached ? { status: 'ready', data: cached } : { status: 'empty' }
    }

    if (this.state.useWorker && this.state.workerReady) {
      this.requestUrgentWorkerRender(index, this.dispatchDvbWorkerRender)
      return { status: 'pending' }
    }

    const rendered = this.dvbParser?.renderAtIndex(index) ?? null
    setCachedFrame(this.state, index, rendered, this.dvbParser?.getLastRenderIssue() ?? null)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
    return rendered ? { status: 'ready', data: rendered } : { status: 'empty' }
  }

  protected buildCueMetadata(
    index: number,
    frameData?: SubtitleData | null,
    includeBounds = true
  ): SubtitleCueMetadata | null {
    if (this.dvbParser) {
      if (frameData !== undefined) {
        return this.dvbParser.getCueMetadata(index, frameData)
      }
      if (this.state.frameCache.has(index)) {
        return this.dvbParser.getCueMetadata(index, this.state.frameCache.get(index) ?? null)
      }
      return this.dvbParser.getCueMetadata(index, includeBounds ? undefined : { includeBounds: false })
    }

    const metadata = this.state.metadata
    if (!metadata || index < 0 || index >= this.state.timestamps.length) return null

    const startTime = this.state.timestamps[index]
    const endTime = this.endTimestamps[index] ?? startTime
    const frame = frameData !== undefined ? frameData : (this.state.frameCache.get(index) ?? null)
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

  protected onSeek(): void {
    this.cancelSeekWork()
  }

  setCacheLimit(limit: number): void {
    this.cacheLimit = applyCacheLimit(this.state, limit)
    this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
  }

  clearFrameCache(): void {
    this.invalidatePresentation()
    this.cancelSeekWork()
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.clearOffscreenFrameMetadata()
    this.lastRenderedIndex = FORCE_RENDER_INDEX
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
    const indices: number[] = []
    for (let index = safeStart; index <= safeEnd; index++) {
      indices.push(index)
    }
    await this.prefetchIndices(
      indices,
      (index) => {
        const rendered = this.dvbParser?.renderAtIndex(index) ?? null
        setCachedFrame(this.state, index, rendered, this.dvbParser?.getLastRenderIssue() ?? null)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      },
      this.dispatchDvbWorkerRender
    )
  }

  async prefetchAroundTime(time: number, before = this.prefetchBefore, after = this.prefetchAfter): Promise<void> {
    const currentIndex = this.findCurrentIndex(time)
    if (currentIndex < 0) return
    const indices = this.buildPrefetchOrder(currentIndex, before, after, this.state.timestamps.length)
    await this.prefetchIndices(
      indices,
      (index) => {
        const rendered = this.dvbParser?.renderAtIndex(index) ?? null
        setCachedFrame(this.state, index, rendered, this.dvbParser?.getLastRenderIssue() ?? null)
        this.emitCacheChange(this.state.frameCache.size, this.state.pendingRenders.size)
      },
      this.dispatchDvbWorkerRender
    )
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

  protected override cleanupDisposedResources(): void {
    super.cleanupDisposedResources()
    this.streamingLoadPartial = false
    this.cachedTimestampsRef = null
    this.cachedEndTimestampsRef = null
    this.cachedCueIndex = -1
    this.state.frameCache.clear()
    this.state.renderIssues.clear()
    this.state.pendingRenders.clear()
    this.releaseWorkerSession(this.state)
    this.dvbParser?.dispose()
    this.dvbParser = null
    this.endTimestamps = new Float64Array(0)
  }
}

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
