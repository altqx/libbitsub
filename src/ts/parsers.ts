import type {
  AutoSubtitleSource,
  OpenedSubtitles,
  SubtitleDiagnosticsOptions,
  SubtitleData,
  SubtitleDiagnosticWarning,
  SubtitleCueMetadata,
  SubtitleCueMetadataOptions,
  SubtitleCompositionData,
  SubtitleFrameRenderOptions,
  SubtitleRenderedFrameData,
  SubtitleParserMetadata,
  SubtitleFrame,
  SubtitleFormatName,
  VobSubFrame,
  RenderResult,
  WasmPgsParser,
  WasmDvbParser,
  WasmVobSubParser,
  WasmSubtitleRenderer
} from './types'
import {
  createSubtitleDiagnosticError,
  createSubtitleWarning,
  formatSubtitleWarningForConsole,
  normalizeSubtitleError,
  warningFromRenderIssue
} from './diagnostics'
import { renderFrameData } from './frame-export'
import { getWasm, initWasm } from './wasm'
import {
  detectSubtitleFormat,
  FrameCache,
  getSubtitleBounds,
  isMksSource,
  spliceTimestamps,
  toClampedView
} from './utils'

const CUE_METADATA_CACHE_LIMIT = 256
const DEFAULT_PARSER_FRAME_CACHE_LIMIT = 24
const DEFAULT_PARSER_FRAME_CACHE_BYTES = 64 * 1024 * 1024

function freeWasmHandle(handle: { free?: () => void } | null | undefined): void {
  if (handle && typeof handle.free === 'function') {
    handle.free()
  }
}

function getBoundedCueMetadata(
  cache: Map<number, SubtitleCueMetadata | null>,
  index: number
): SubtitleCueMetadata | null | undefined {
  if (!cache.has(index)) return undefined
  const value = cache.get(index) ?? null
  cache.delete(index)
  cache.set(index, value)
  return value
}

function setBoundedCueMetadata(
  cache: Map<number, SubtitleCueMetadata | null>,
  index: number,
  value: SubtitleCueMetadata | null,
  limit = CUE_METADATA_CACHE_LIMIT
): void {
  if (cache.has(index)) cache.delete(index)
  cache.set(index, value)
  while (cache.size > limit) {
    const oldestKey = cache.keys().next().value
    if (oldestKey === undefined) break
    cache.delete(oldestKey)
  }
}

function trailingCueLookbackIndex(previousCount: number, currentCount: number): number {
  return Math.max(0, Math.min(previousCount, currentCount) - 1)
}

function invalidateTrailingCueMetadata(
  cache: Map<number, SubtitleCueMetadata | null>,
  previousCount: number,
  currentCount: number
): void {
  if (currentCount < previousCount) {
    cache.clear()
  } else if (previousCount > 0) {
    cache.delete(previousCount - 1)
  }
}

function isTransientSparseRangeIssue(issue: string | null): boolean {
  return issue === 'RANGE_MISSING' || issue === 'RANGE_TRUNCATED'
}

function assertNonEmptyIdxTimestamps(timestamps: Float64Array, idxContent: string): void {
  if (timestamps.length === 0 && idxContent.trim().length > 0) {
    throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
      format: 'vobsub'
    })
  }
}

function resolveCueMetadataArgs(optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null): {
  includeBounds: boolean
  hasExplicitFrame: boolean
  explicitFrame: SubtitleData | null | undefined
} {
  if (optionsOrFrame === undefined) {
    return { includeBounds: true, hasExplicitFrame: false, explicitFrame: undefined }
  }
  if (optionsOrFrame === null || 'compositionData' in optionsOrFrame) {
    return { includeBounds: true, hasExplicitFrame: true, explicitFrame: optionsOrFrame }
  }
  return {
    includeBounds: optionsOrFrame.includeBounds ?? true,
    hasExplicitFrame: false,
    explicitFrame: undefined
  }
}

interface CompositionFrameSource {
  getCompositionWidth(index: number): number
  getCompositionHeight(index: number): number
  getCompositionX(index: number): number
  getCompositionY(index: number): number
  getCompositionRgba(index: number): Uint8Array
  free?: () => void
}

function convertCompositionFrame(
  source: CompositionFrameSource,
  screenWidth: number,
  screenHeight: number,
  count: number,
  options: {
    format: SubtitleFormatName | undefined
    invalidDimensionsMessage: string
    warnOnZeroDimensions: boolean
    emitWarning: (warning: SubtitleDiagnosticWarning) => void
  }
): SubtitleData {
  try {
    const compositionData: SubtitleCompositionData[] = []

    for (let i = 0; i < count; i++) {
      const width = source.getCompositionWidth(i)
      const height = source.getCompositionHeight(i)
      const rgba = source.getCompositionRgba(i)
      const expectedLength = width * height * 4

      if (width > 0 && height > 0 && rgba.length === expectedLength) {
        compositionData.push({
          pixelData: new ImageData(toClampedView(rgba), width, height),
          x: source.getCompositionX(i),
          y: source.getCompositionY(i)
        })
      } else if (options.warnOnZeroDimensions || (width > 0 && height > 0)) {
        options.emitWarning(
          createSubtitleWarning('INVALID_FRAME_DATA', options.invalidDimensionsMessage, {
            format: options.format,
            details: {
              expectedLength,
              actualLength: rgba.length,
              width,
              height
            }
          })
        )
      }
    }

    return {
      width: screenWidth,
      height: screenHeight,
      compositionData
    }
  } finally {
    freeWasmHandle(source)
  }
}

interface CachedTimestampInterval {
  index: number
  startMs: number
  endMs: number
}

interface FrameCacheHit {
  hit: true
  frame: SubtitleData | undefined
  issue: string | null
}

interface FrameCacheMiss {
  hit: false
}

class ParserFrameCache {
  private readonly frames = new FrameCache()
  private readonly issues = new Map<number, string | null>()
  private readonly maxEntries: number
  private readonly maxBytes: number

  constructor(maxEntries = DEFAULT_PARSER_FRAME_CACHE_LIMIT, maxBytes = DEFAULT_PARSER_FRAME_CACHE_BYTES) {
    this.maxEntries = maxEntries
    this.maxBytes = maxBytes
  }

  peek(index: number): SubtitleData | null | undefined {
    return this.frames.get(index)
  }

  get(index: number): FrameCacheHit | FrameCacheMiss {
    if (!this.frames.has(index)) {
      return { hit: false }
    }
    const frame = this.frames.get(index) ?? null
    const issue = this.issues.get(index) ?? null
    this.frames.touch(index)
    return { hit: true, frame: frame ?? undefined, issue }
  }

  set(index: number, frame: SubtitleData | undefined, issue: string | null): void {
    if (this.frames.has(index)) {
      this.frames.delete(index)
    }
    this.frames.set(index, frame ?? null)
    this.issues.set(index, issue)
    this.evict()
  }

  deleteWhere(predicate: (index: number, frame: SubtitleData | null, issue: string | null) => boolean): void {
    const toDelete: number[] = []
    for (const index of this.frames.keys()) {
      const frame = this.frames.get(index) ?? null
      const issue = this.issues.get(index) ?? null
      if (predicate(index, frame, issue)) {
        toDelete.push(index)
      }
    }
    for (const index of toDelete) {
      this.frames.delete(index)
      this.issues.delete(index)
    }
  }

  clear(): void {
    this.frames.clear()
    this.issues.clear()
  }

  private evict(): void {
    while (this.frames.size > this.maxEntries || (this.frames.size > 1 && this.frames.bytes > this.maxBytes)) {
      const oldestKey = this.frames.keys().next().value
      if (oldestKey === undefined) break
      this.frames.delete(oldestKey)
      this.issues.delete(oldestKey)
    }
  }
}

export interface WasmSubtitleHandle<TFrame> {
  readonly count: number
  readonly lastRenderIssue: string
  findIndexAtTimestamp(timeMs: number): number
  getCueStartTime(index: number): number
  getCueEndTime(index: number): number
  renderAtIndex(index: number): TFrame | undefined
  clearCache(): void
  free(): void
}

export abstract class BaseSubtitleParser<THandle extends WasmSubtitleHandle<TFrame>, TFrame> {
  protected timestamps: Float64Array = new Float64Array(0)
  protected cueMetadataCache: Map<number, SubtitleCueMetadata | null> = new Map()
  private frameCache = new ParserFrameCache()
  private lastTimestampInterval: CachedTimestampInterval | null = null
  private lastCachedRenderIssue: string | null | undefined = undefined
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  protected abstract getHandle(): THandle | null
  protected abstract clearHandle(): void
  protected abstract getDiagnosticFormat(): SubtitleFormatName | undefined
  protected abstract convertWasmFrame(frame: TFrame): SubtitleData
  protected abstract buildCueMetadata(
    handle: THandle,
    index: number,
    startTime: number,
    endTime: number,
    frame: SubtitleData | undefined,
    includeBounds: boolean
  ): SubtitleCueMetadata

  protected canReadCueMetadata(): boolean {
    return true
  }

  protected shouldCacheRenderMiss(_issue: string | null): boolean {
    return true
  }

  protected getIntervalEndMs(index: number, handle: THandle): number {
    return handle.getCueEndTime(index)
  }

  protected getNextTimestampOrInfinity(index: number): number {
    return index + 1 < this.timestamps.length ? this.timestamps[index + 1] : Number.POSITIVE_INFINITY
  }

  protected invalidateRenderCaches(): void {
    this.frameCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  protected invalidateCaches(): void {
    this.invalidateRenderCaches()
    this.cueMetadataCache.clear()
  }

  protected invalidateSparseRangeCache(predicate: (index: number, frame: SubtitleData | null) => boolean): void {
    this.frameCache.deleteWhere((index, frame) => predicate(index, frame))
    this.cueMetadataCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  protected readWasmLastRenderIssue(): string | null {
    const issue = this.getHandle()?.lastRenderIssue?.trim()
    return issue ? issue : null
  }

  /**
   * Get all timestamps in milliseconds.
   */
  getTimestamps(): Float64Array {
    return this.timestamps
  }

  /**
   * Get the number of subtitle entries.
   */
  get count(): number {
    return this.getHandle()?.count ?? 0
  }

  /**
   * Find the subtitle index for a given timestamp in seconds.
   */
  findIndexAtTimestamp(timeSeconds: number): number {
    const handle = this.getHandle()
    if (!handle) return -1
    const timeMs = timeSeconds * 1000
    const cached = this.lastTimestampInterval
    if (cached && timeMs >= cached.startMs && timeMs < cached.endMs) {
      return cached.index
    }

    const index = handle.findIndexAtTimestamp(timeMs)
    if (index >= 0 && index < this.timestamps.length) {
      const startMs = this.timestamps[index]
      const endMs = this.getIntervalEndMs(index, handle)
      this.lastTimestampInterval = startMs >= 0 && startMs < endMs ? { index, startMs, endMs } : null
    } else {
      this.lastTimestampInterval = null
    }
    return index
  }

  /**
   * Get the cue end time in milliseconds without decoding pixels.
   */
  getCueEndTime(index: number): number {
    const handle = this.getHandle()
    if (!handle || index < 0 || index >= this.count) return -1
    return handle.getCueEndTime(index)
  }

  renderAtIndex(index: number): SubtitleData | undefined {
    const handle = this.getHandle()
    if (!handle) return undefined

    const cached = this.frameCache.get(index)
    if (cached.hit) {
      this.lastCachedRenderIssue = cached.issue
      return cached.frame
    }

    this.lastCachedRenderIssue = undefined
    const frame = handle.renderAtIndex(index)
    if (!frame) {
      const issue = this.readWasmLastRenderIssue()
      const warning = warningFromRenderIssue(issue, {
        format: this.getDiagnosticFormat(),
        cueIndex: index
      })
      if (warning) this.emitWarning(warning)
      if (this.shouldCacheRenderMiss(issue)) {
        this.frameCache.set(index, undefined, issue)
      }
      return undefined
    }

    const converted = this.convertWasmFrame(frame)
    const issue = this.readWasmLastRenderIssue()
    this.frameCache.set(index, converted, issue)
    return converted
  }

  getLastRenderIssue(): string | null {
    if (this.lastCachedRenderIssue !== undefined) {
      return this.lastCachedRenderIssue
    }
    return this.readWasmLastRenderIssue()
  }

  getCueMetadata(
    index: number,
    optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null
  ): SubtitleCueMetadata | null {
    const handle = this.getHandle()
    if (!handle || !this.canReadCueMetadata() || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const { includeBounds, hasExplicitFrame, explicitFrame } = resolveCueMetadataArgs(optionsOrFrame)
    const startTime = index < this.timestamps.length ? this.timestamps[index] : handle.getCueStartTime(index)
    const endTime = this.getCueEndTime(index)
    const cachedFrame = hasExplicitFrame ? undefined : this.frameCache.peek(index)
    const frame = hasExplicitFrame
      ? (explicitFrame ?? undefined)
      : includeBounds
        ? this.renderAtIndex(index)
        : (cachedFrame ?? undefined)

    const cueMetadata = this.buildCueMetadata(handle, index, startTime, endTime, frame, includeBounds)

    if (hasExplicitFrame || includeBounds || cachedFrame !== undefined) {
      setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
    }
    return cueMetadata
  }

  /**
   * Render subtitle at the given timestamp in seconds.
   */
  renderAtTimestamp(timeSeconds: number): SubtitleData | undefined {
    const index = this.findIndexAtTimestamp(timeSeconds)
    if (index < 0) return undefined
    return this.renderAtIndex(index)
  }

  /**
   * Render flattened frame pixels at the given index.
   */
  renderFrameDataAtIndex(
    index: number,
    options: SubtitleFrameRenderOptions = {}
  ): SubtitleRenderedFrameData | undefined {
    const frame = this.renderAtIndex(index)
    return frame ? (renderFrameData(frame, options) ?? undefined) : undefined
  }

  /**
   * Render flattened frame pixels at the given timestamp in seconds.
   */
  renderFrameDataAtTimestamp(
    timeSeconds: number,
    options: SubtitleFrameRenderOptions = {}
  ): SubtitleRenderedFrameData | undefined {
    const frame = this.renderAtTimestamp(timeSeconds)
    return frame ? (renderFrameData(frame, options) ?? undefined) : undefined
  }

  clearCache(): void {
    this.getHandle()?.clearCache()
    this.invalidateCaches()
  }

  dispose(): void {
    this.getHandle()?.free()
    this.clearHandle()
    this.timestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  protected emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
  }
}

/**
 * Low-level PGS subtitle parser using WASM.
 * Use this for programmatic access to PGS data without video integration.
 */
export class PgsParser extends BaseSubtitleParser<WasmPgsParser, SubtitleFrame> {
  private parser: WasmPgsParser | null = null

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    super(options)
    const wasm = getWasm()
    this.parser = new wasm.PgsParser()
  }

  protected getHandle(): WasmPgsParser | null {
    return this.parser
  }

  protected clearHandle(): void {
    this.parser = null
  }

  protected getDiagnosticFormat(): SubtitleFormatName {
    return 'pgs'
  }

  protected override getIntervalEndMs(index: number): number {
    return this.getNextTimestampOrInfinity(index)
  }

  load(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const count = this.parser.parse(data)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  reset(): void {
    this.parser?.reset()
    this.timestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  feed(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const previousCount = this.timestamps.length
      const added = this.parser.feed(data)
      const currentCount = this.parser.count
      if (added > 0 || previousCount !== currentCount) {
        const base = Math.min(previousCount, currentCount)
        this.timestamps = spliceTimestamps(this.timestamps, base, this.parser.getTimestampsFrom(base))
        this.invalidateRenderCaches()
        invalidateTrailingCueMetadata(this.cueMetadataCache, previousCount, currentCount)
      }
      return added
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  finishFeed(): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const previousCount = this.timestamps.length
      const count = this.parser.finishFeed()
      this.timestamps = this.parser.getTimestamps()
      this.invalidateRenderCaches()
      if (count !== previousCount) {
        invalidateTrailingCueMetadata(this.cueMetadataCache, previousCount, count)
      }
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  get pendingLen(): number {
    return this.parser?.pendingLen ?? 0
  }

  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'pgs',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0
    }
  }

  protected buildCueMetadata(
    parser: WasmPgsParser,
    index: number,
    startTime: number,
    endTime: number,
    frame: SubtitleData | undefined
  ): SubtitleCueMetadata {
    return {
      index,
      format: 'pgs',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: parser.screenWidth,
      screenHeight: parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: parser.getCueCompositionCount(index),
      paletteId: parser.getCuePaletteId(index),
      compositionState: parser.getCueCompositionState(index)
    }
  }

  protected convertWasmFrame(frame: SubtitleFrame): SubtitleData {
    return this.convertFrame(frame)
  }

  private convertFrame(frame: SubtitleFrame): SubtitleData {
    return convertCompositionFrame(frame, frame.width, frame.height, frame.getCompositionCount(), {
      format: 'pgs',
      invalidDimensionsMessage: 'Invalid PGS composition buffer dimensions during frame conversion.',
      warnOnZeroDimensions: true,
      emitWarning: (warning) => this.emitWarning(warning)
    })
  }
}

/**
 * Low-level DVB subtitle parser using WASM.
 * Use this for programmatic access to DVB data without video integration.
 */
export class DvbParser extends BaseSubtitleParser<WasmDvbParser, SubtitleFrame> {
  private parser: WasmDvbParser | null = null
  private endTimestamps: Float64Array = new Float64Array(0)

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    super(options)
    const wasm = getWasm()
    this.parser = new wasm.DvbParser()
  }

  protected getHandle(): WasmDvbParser | null {
    return this.parser
  }

  protected clearHandle(): void {
    this.parser = null
  }

  protected getDiagnosticFormat(): SubtitleFormatName {
    return 'dvb'
  }

  protected override getIntervalEndMs(index: number, parser: WasmDvbParser): number {
    return index < this.endTimestamps.length ? this.endTimestamps[index] : parser.getCueEndTime(index)
  }

  load(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const count = this.parser.parse(data)
      this.timestamps = this.parser.getTimestamps()
      this.endTimestamps = this.parser.getEndTimestamps()
      this.invalidateCaches()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  reset(): void {
    this.parser?.reset()
    this.timestamps = new Float64Array(0)
    this.endTimestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  feed(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const previousCount = this.timestamps.length
      const added = this.parser.feed(data)
      const currentCount = this.parser.count
      if (added > 0 || previousCount !== currentCount) {
        const base = trailingCueLookbackIndex(previousCount, currentCount)
        this.timestamps = spliceTimestamps(this.timestamps, base, this.parser.getTimestampsFrom(base))
        this.endTimestamps = spliceTimestamps(this.endTimestamps, base, this.parser.getEndTimestampsFrom(base))
        this.invalidateRenderCaches()
        invalidateTrailingCueMetadata(this.cueMetadataCache, previousCount, currentCount)
      }
      return added
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  finishFeed(): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const previousCount = this.timestamps.length
      const count = this.parser.finishFeed()
      this.timestamps = this.parser.getTimestamps()
      this.endTimestamps = this.parser.getEndTimestamps()
      this.invalidateRenderCaches()
      if (count !== previousCount) {
        invalidateTrailingCueMetadata(this.cueMetadataCache, previousCount, count)
      }
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  get pendingLen(): number {
    return this.parser?.pendingLen ?? 0
  }

  getEndTimestamps(): Float64Array {
    return this.endTimestamps
  }

  override getCueEndTime(index: number): number {
    if (!this.parser || index < 0 || index >= this.count) return -1
    return index < this.endTimestamps.length ? this.endTimestamps[index] : this.parser.getCueEndTime(index)
  }

  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'dvb',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0
    }
  }

  protected buildCueMetadata(
    parser: WasmDvbParser,
    index: number,
    startTime: number,
    endTime: number,
    frame: SubtitleData | undefined
  ): SubtitleCueMetadata {
    return {
      index,
      format: 'dvb',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: parser.screenWidth,
      screenHeight: parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: parser.getCueCompositionCount(index),
      compositionState: parser.getCuePageState(index)
    }
  }

  protected convertWasmFrame(frame: SubtitleFrame): SubtitleData {
    return this.convertFrame(frame)
  }

  private convertFrame(frame: SubtitleFrame): SubtitleData {
    return convertCompositionFrame(frame, frame.width, frame.height, frame.getCompositionCount(), {
      format: 'dvb',
      invalidDimensionsMessage: 'Invalid DVB composition buffer dimensions during frame conversion.',
      warnOnZeroDimensions: true,
      emitWarning: (warning) => this.emitWarning(warning)
    })
  }

  override dispose(): void {
    super.dispose()
    this.endTimestamps = new Float64Array(0)
  }
}

/**
 * Low-level VobSub subtitle parser using WASM.
 * Use this for programmatic access to VobSub data without video integration.
 */
export class VobSubParserLowLevel extends BaseSubtitleParser<WasmVobSubParser, VobSubFrame> {
  private parser: WasmVobSubParser | null = null

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    super(options)
    const wasm = getWasm()
    this.parser = new wasm.VobSubParser()
  }

  protected getHandle(): WasmVobSubParser | null {
    return this.parser
  }

  protected clearHandle(): void {
    this.parser = null
  }

  protected getDiagnosticFormat(): SubtitleFormatName {
    return 'vobsub'
  }

  protected override shouldCacheRenderMiss(issue: string | null): boolean {
    return !isTransientSparseRangeIssue(issue)
  }

  private loadIdxWith(idxContent: string, load: (parser: WasmVobSubParser) => void): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      load(this.parser)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()
      assertNonEmptyIdxTimestamps(this.timestamps, idxContent)
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub', fallbackCode: 'BAD_IDX' })
    }
  }

  loadFromData(idxContent: string, subData: Uint8Array): void {
    this.loadIdxWith(idxContent, (parser) => parser.loadFromData(idxContent, subData))
  }

  loadFromIdx(idxContent: string): void {
    this.loadIdxWith(idxContent, (parser) => parser.loadFromIdx(idxContent))
  }

  attachSubData(subData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.attachSubData(subData)
      this.invalidateCaches()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  get hasSubData(): boolean {
    return this.parser?.hasSubData ?? false
  }

  getCueFilePositions(): Float64Array {
    return this.parser?.getCueFilePositions() ?? new Float64Array(0)
  }

  setSubTotalSize(totalBytes: number): void {
    this.parser?.setSubTotalSize(totalBytes)
  }

  addSubRange(startOffset: number, data: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const endOffset = startOffset + data.byteLength
      this.parser.addSubRange(startOffset, data)
      this.invalidateSparseRangeCache((index, frame) => {
        if (frame === null) return true
        const pos = this.parser?.getCueFilePosition(index) ?? -1
        return pos >= startOffset && pos < endOffset
      })
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  hasSubRangeForCue(index: number): boolean {
    return this.parser?.hasSubRangeForCue(index) ?? false
  }

  get sparseBytesLoaded(): number {
    return this.parser?.sparseBytesLoaded ?? 0
  }

  loadFromSubOnly(subData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.loadFromSubOnly(subData)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  /**
   * Load VobSub from an .mks Matroska subtitle container.
   */
  loadFromMks(mksData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.timestamps = new Float64Array(0)
      this.invalidateCaches()
      this.parser.loadFromMks(mksData)
      this.timestamps = this.parser.getTimestamps()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'vobsub',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0,
      language: this.parser?.language || null,
      trackId: this.parser?.trackId || null,
      hasIdxMetadata: this.parser?.hasIdxMetadata ?? false
    }
  }

  protected buildCueMetadata(
    parser: WasmVobSubParser,
    index: number,
    startTime: number,
    endTime: number,
    frame: SubtitleData | undefined,
    includeBounds: boolean
  ): SubtitleCueMetadata {
    return {
      index,
      format: 'vobsub',
      startTime,
      endTime,
      duration: startTime >= 0 && endTime >= 0 ? Math.max(0, endTime - startTime) : -1,
      screenWidth: parser.screenWidth,
      screenHeight: parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: frame ? frame.compositionData.length : includeBounds ? 0 : 1,
      language: parser.language || null,
      trackId: parser.trackId || null,
      filePosition: parser.getCueFilePosition(index)
    }
  }

  protected convertWasmFrame(frame: VobSubFrame): SubtitleData {
    return this.convertFrame(frame)
  }

  private convertFrame(frame: VobSubFrame): SubtitleData {
    try {
      const screenWidth = frame.screenWidth
      const screenHeight = frame.screenHeight
      const width = frame.width
      const height = frame.height

      if (width === 0 && height === 0 && (typeof frame.getRgbaLen === 'function' ? frame.getRgbaLen() === 0 : true)) {
        return {
          width: screenWidth,
          height: screenHeight,
          compositionData: []
        }
      }

      const rgba = frame.getRgba()
      const expectedLength = width * height * 4

      if (rgba.length !== expectedLength || width === 0 || height === 0) {
        this.emitWarning(
          createSubtitleWarning(
            'INVALID_FRAME_DATA',
            'Invalid VobSub frame buffer dimensions during frame conversion.',
            {
              format: 'vobsub',
              details: {
                expectedLength,
                actualLength: rgba.length,
                width,
                height
              }
            }
          )
        )
        return {
          width: screenWidth,
          height: screenHeight,
          compositionData: []
        }
      }

      return {
        width: screenWidth,
        height: screenHeight,
        compositionData: [
          {
            pixelData: new ImageData(toClampedView(rgba), width, height),
            x: frame.x,
            y: frame.y
          }
        ]
      }
    } finally {
      freeWasmHandle(frame)
    }
  }

  setDebandEnabled(enabled: boolean): void {
    this.parser?.setDebandEnabled(enabled)
    this.invalidateCaches()
  }

  /**
   * Set debanding threshold (0-255, default: 64).
   */
  setDebandThreshold(threshold: number): void {
    this.parser?.setDebandThreshold(threshold)
    this.invalidateCaches()
  }

  /**
   * Set debanding sample range in pixels (1-64, default: 15).
   */
  setDebandRange(range: number): void {
    this.parser?.setDebandRange(range)
    this.invalidateCaches()
  }

  get debandEnabled(): boolean {
    return this.parser?.debandEnabled ?? true
  }
}

/**
 * Unified subtitle parser that handles PGS, VobSub, and DVB formats.
 */
export class UnifiedSubtitleParser extends BaseSubtitleParser<WasmSubtitleRenderer, RenderResult> {
  private renderer: WasmSubtitleRenderer | null = null

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    super(options)
    const wasm = getWasm()
    this.renderer = new wasm.SubtitleRenderer()
  }

  protected getHandle(): WasmSubtitleRenderer | null {
    return this.renderer
  }

  protected clearHandle(): void {
    this.renderer = null
  }

  protected getDiagnosticFormat(): SubtitleFormatName | undefined {
    return this.format ?? undefined
  }

  protected override canReadCueMetadata(): boolean {
    return this.format !== null
  }

  protected override getIntervalEndMs(index: number, renderer: WasmSubtitleRenderer): number {
    return this.format === 'pgs' ? this.getNextTimestampOrInfinity(index) : renderer.getCueEndTime(index)
  }

  loadPgs(data: Uint8Array): number {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      const count = this.renderer.loadPgs(data)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  /**
   * Load DVB subtitle data (`"DV"` framed and/or MPEG PES).
   */
  loadDvb(data: Uint8Array): number {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      const count = this.renderer.loadDvb(data)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  loadVobSub(idxContent: string, subData: Uint8Array): void {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      this.renderer.loadVobSub(idxContent, subData)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()
      assertNonEmptyIdxTimestamps(this.timestamps, idxContent)
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub', fallbackCode: 'BAD_IDX' })
    }
  }

  loadVobSubOnly(subData: Uint8Array): void {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      this.renderer.loadVobSubOnly(subData)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  /**
   * Load VobSub from an .mks Matroska subtitle container.
   */
  loadVobSubMks(mksData: Uint8Array): void {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      this.timestamps = new Float64Array(0)
      this.invalidateCaches()
      this.renderer.loadVobSubMks(mksData)
      this.timestamps = this.renderer.getTimestamps()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  /** Load subtitle data with automatic format detection. */
  loadAuto(source: AutoSubtitleSource): SubtitleFormatName {
    const format = detectSubtitleFormat(source)
    if (!format) {
      throw createSubtitleDiagnosticError('UNSUPPORTED_FORMAT', 'Unable to detect subtitle format.')
    }

    if (format === 'pgs' || format === 'dvb') {
      const data = source.data ?? source.subData
      if (!data) {
        throw createSubtitleDiagnosticError(
          'MISSING_INPUT',
          `No binary subtitle data provided for ${format.toUpperCase()}.`,
          { format }
        )
      }
      const bytes = data instanceof Uint8Array ? data : new Uint8Array(data)
      if (format === 'pgs') this.loadPgs(bytes)
      else this.loadDvb(bytes)
      return format
    }

    const subBinary = source.subData ?? source.data
    if (!subBinary) {
      throw createSubtitleDiagnosticError('MISSING_INPUT', 'No SUB binary data provided for VobSub.', {
        format: 'vobsub'
      })
    }

    const subData = subBinary instanceof Uint8Array ? subBinary : new Uint8Array(subBinary)

    if (source.idxContent) {
      this.loadVobSub(source.idxContent, subData)
    } else if (isMksSource(source)) {
      this.loadVobSubMks(subData)
    } else {
      this.loadVobSubOnly(subData)
    }

    return 'vobsub'
  }

  get format(): SubtitleFormatName | null {
    const fmt = this.renderer?.format
    if (fmt === 0) return 'pgs'
    if (fmt === 1) return 'vobsub'
    if (fmt === 2) return 'dvb'
    return null
  }

  getMetadata(): SubtitleParserMetadata | null {
    if (!this.renderer || !this.format) return null

    return {
      format: this.format,
      cueCount: this.count,
      screenWidth: this.renderer.screenWidth,
      screenHeight: this.renderer.screenHeight,
      language: this.format === 'vobsub' ? this.renderer.language || null : null,
      trackId: this.format === 'vobsub' ? this.renderer.trackId || null : null,
      hasIdxMetadata: this.format === 'vobsub' ? this.renderer.hasIdxMetadata : undefined
    }
  }

  protected buildCueMetadata(
    renderer: WasmSubtitleRenderer,
    index: number,
    startTime: number,
    endTime: number,
    frame: SubtitleData | undefined,
    includeBounds: boolean
  ): SubtitleCueMetadata {
    const format = this.format!
    const compositionCount = frame
      ? frame.compositionData.length
      : includeBounds
        ? 0
        : renderer.getCueCompositionCount(index)

    return {
      index,
      format,
      startTime,
      endTime,
      duration: startTime >= 0 && endTime >= 0 ? Math.max(0, endTime - startTime) : -1,
      screenWidth: renderer.screenWidth,
      screenHeight: renderer.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount,
      language: format === 'vobsub' ? renderer.language || null : null,
      trackId: format === 'vobsub' ? renderer.trackId || null : null
    }
  }

  protected convertWasmFrame(result: RenderResult): SubtitleData {
    return this.convertResult(result)
  }

  private convertResult(result: RenderResult): SubtitleData {
    return convertCompositionFrame(result, result.screenWidth, result.screenHeight, result.compositionCount, {
      format: this.format ?? undefined,
      invalidDimensionsMessage: 'Invalid unified subtitle render buffer dimensions during frame conversion.',
      warnOnZeroDimensions: false,
      emitWarning: (warning) => this.emitWarning(warning)
    })
  }

  override dispose(): void {
    this.renderer?.dispose()
    super.dispose()
  }
}

/**
 * Open subtitle data with automatic format detection and return a normalized low-level handle.
 */
export async function openSubtitles(
  source: AutoSubtitleSource,
  options: SubtitleDiagnosticsOptions = {}
): Promise<OpenedSubtitles> {
  await initWasm()

  const parser = new UnifiedSubtitleParser(options)

  try {
    const format = parser.loadAuto(source)
    const metadata = parser.getMetadata()

    if (!metadata) {
      throw createSubtitleDiagnosticError('UNKNOWN', 'Subtitle source loaded without parser metadata.', {
        format
      })
    }

    const timestamps = parser.getTimestamps()

    return {
      format,
      metadata,
      timestamps,
      renderAtIndex: (index) => parser.renderAtIndex(index),
      renderAtTimestamp: (timeSeconds) => parser.renderAtTimestamp(timeSeconds),
      renderFrameDataAtIndex: (index, renderOptions = {}) => parser.renderFrameDataAtIndex(index, renderOptions),
      renderFrameDataAtTimestamp: (timeSeconds, renderOptions = {}) =>
        parser.renderFrameDataAtTimestamp(timeSeconds, renderOptions),
      getCueMetadata: (index, cueOptions) => parser.getCueMetadata(index, cueOptions),
      getCueEndTime: (index) => parser.getCueEndTime(index),
      getLastRenderIssue: () => parser.getLastRenderIssue(),
      clearCache: () => parser.clearCache(),
      dispose: () => parser.dispose()
    }
  } catch (error) {
    parser.dispose()
    throw error
  }
}
