/**
 * Low-level subtitle parsers for libbitsub.
 * Use these for programmatic access to subtitle data without video integration.
 */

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
import { initWasm } from './wasm'
import { getWasm } from './wasm'
import { detectSubtitleFormat, FrameCache, getSubtitleBounds, isMksSource, spliceTimestamps } from './utils'

function rgbaToImageData(rgba: Uint8Array, width: number, height: number): ImageData {
  if (rgba.buffer instanceof ArrayBuffer) {
    return new ImageData(new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength), width, height)
  }
  const copy = new Uint8ClampedArray(rgba.byteLength)
  copy.set(rgba)
  return new ImageData(copy, width, height)
}

const CUE_METADATA_CACHE_LIMIT = 256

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

const DEFAULT_PARSER_FRAME_CACHE_LIMIT = 24
const DEFAULT_PARSER_FRAME_CACHE_BYTES = 64 * 1024 * 1024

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
    this.issues.delete(index)
    this.issues.set(index, issue)
    return { hit: true, frame: frame ?? undefined, issue }
  }

  set(index: number, frame: SubtitleData | undefined, issue: string | null): void {
    if (this.frames.has(index)) {
      this.frames.delete(index)
      this.issues.delete(index)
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

interface WasmPgsParserWithFeed extends WasmPgsParser {
  getTimestampsFrom(start: number): Float64Array
  reset(): void
  feed(data: Uint8Array): number
  finishFeed(): number
  readonly pendingLen: number
}

interface WasmDvbParserWithFeed extends WasmDvbParser {
  reset(): void
  feed(data: Uint8Array): number
  finishFeed(): number
  readonly pendingLen: number
  getEndTimestamps(): Float64Array
  getTimestampsFrom(start: number): Float64Array
  getEndTimestampsFrom(start: number): Float64Array
  getCueCompositionCount(index: number): number
  getCuePageState(index: number): number
}

interface WasmVobSubParserWithMks extends WasmVobSubParser {
  loadFromMks(data: Uint8Array): void
  loadFromIdx(idxContent: string): void
  attachSubData(data: Uint8Array): void
  readonly hasSubData: boolean
  getCueFilePositions(): Float64Array
  setSubTotalSize(totalBytes: number): void
  readonly subTotalSize: number
  addSubRange(startOffset: number, data: Uint8Array): void
  hasSubRangeForCue(index: number): boolean
  readonly sparseBytesLoaded: number
}

interface WasmSubtitleRendererWithMks extends WasmSubtitleRenderer {
  loadVobSubMks(data: Uint8Array): void
  loadDvb(data: Uint8Array): number
}

/**
 * Low-level PGS subtitle parser using WASM.
 * Use this for programmatic access to PGS data without video integration.
 */
export class PgsParser {
  private parser: WasmPgsParserWithFeed | null = null
  private timestamps: Float64Array = new Float64Array(0)
  private frameCache = new ParserFrameCache()
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private lastTimestampInterval: CachedTimestampInterval | null = null
  private lastCachedRenderIssue: string | null | undefined = undefined
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.PgsParser() as WasmPgsParserWithFeed
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  private invalidateRenderCaches(): void {
    this.frameCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  private invalidateCaches(): void {
    this.invalidateRenderCaches()
    this.cueMetadataCache.clear()
  }

  private readWasmLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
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
      if (added > 0 || previousCount !== this.parser.count) {
        // Fetch only the new entries; refetching the full history per chunk is quadratic.
        const base = Math.min(previousCount, this.parser.count)
        this.timestamps = spliceTimestamps(this.timestamps, base, this.parser.getTimestampsFrom(base))
        this.invalidateRenderCaches()
        if (this.parser.count < previousCount) {
          this.cueMetadataCache.clear()
        } else if (previousCount > 0) {
          // Only the previous last cue can have its endTime updated by newly appended cues.
          this.cueMetadataCache.delete(previousCount - 1)
        }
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
      if (count < previousCount) {
        this.cueMetadataCache.clear()
      } else if (count > previousCount && previousCount > 0) {
        this.cueMetadataCache.delete(previousCount - 1)
      }
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  get pendingLen(): number {
    return this.parser?.pendingLen ?? 0
  }

  /**
   * Get all timestamps in milliseconds.
   */
  getTimestamps(): Float64Array {
    return this.timestamps
  }

  /**
   * Get the number of display sets.
   */
  get count(): number {
    return this.parser?.count ?? 0
  }

  /**
   * Find the display set index for a given timestamp in seconds.
   */
  findIndexAtTimestamp(timeSeconds: number): number {
    if (!this.parser) return -1
    const timeMs = timeSeconds * 1000
    const cached = this.lastTimestampInterval
    if (cached && timeMs >= cached.startMs && timeMs < cached.endMs) {
      return cached.index
    }

    const index = this.parser.findIndexAtTimestamp(timeMs)
    if (index >= 0 && index < this.timestamps.length) {
      const startMs = this.timestamps[index]
      const endMs = index + 1 < this.timestamps.length ? this.timestamps[index + 1] : Number.POSITIVE_INFINITY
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
    if (!this.parser || index < 0 || index >= this.count) return -1
    return this.parser.getCueEndTime(index)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const cached = this.frameCache.get(index)
    if (cached.hit) {
      this.lastCachedRenderIssue = cached.issue
      return cached.frame
    }

    this.lastCachedRenderIssue = undefined
    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const issue = this.readWasmLastRenderIssue()
      const warning = warningFromRenderIssue(issue, { format: 'pgs', cueIndex: index })
      if (warning) this.emitWarning(warning)
      this.frameCache.set(index, undefined, issue)
      return undefined
    }

    const converted = this.convertFrame(frame)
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

  /** Get parser-level metadata. */
  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'pgs',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0
    }
  }

  /** Get cue metadata for the given index. */
  getCueMetadata(
    index: number,
    optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null
  ): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const { includeBounds, hasExplicitFrame, explicitFrame } = resolveCueMetadataArgs(optionsOrFrame)
    const startTime = index < this.timestamps.length ? this.timestamps[index] : this.parser.getCueStartTime(index)
    const endTime = this.parser.getCueEndTime(index)
    const cachedFrame = hasExplicitFrame ? undefined : this.frameCache.peek(index)
    const frame = hasExplicitFrame
      ? (explicitFrame ?? undefined)
      : includeBounds
        ? this.renderAtIndex(index)
        : (cachedFrame ?? undefined)

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: 'pgs',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: this.parser.screenWidth,
      screenHeight: this.parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: this.parser.getCueCompositionCount(index),
      paletteId: this.parser.getCuePaletteId(index),
      compositionState: this.parser.getCueCompositionState(index)
    }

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

  /**
   * Convert WASM frame to SubtitleData.
   */
  private convertFrame(frame: SubtitleFrame): SubtitleData {
    try {
      const compositionData: SubtitleCompositionData[] = []
      const count =
        typeof frame.getCompositionCount === 'function' ? frame.getCompositionCount() : frame.compositionCount

      for (let i = 0; i < count; i++) {
        const width = frame.getCompositionWidth(i)
        const height = frame.getCompositionHeight(i)
        const rgba = frame.getCompositionRgba(i)
        const expectedLength = width * height * 4

        // Validate buffer size
        if (rgba.length !== expectedLength || width === 0 || height === 0) {
          this.emitWarning(
            createSubtitleWarning(
              'INVALID_FRAME_DATA',
              'Invalid PGS composition buffer dimensions during frame conversion.',
              {
                format: 'pgs',
                details: {
                  expectedLength,
                  actualLength: rgba.length,
                  width,
                  height
                }
              }
            )
          )
          continue
        }

        compositionData.push({
          pixelData: rgbaToImageData(rgba, width, height),
          x: frame.getCompositionX(i),
          y: frame.getCompositionY(i)
        })
      }

      return {
        width: frame.width,
        height: frame.height,
        compositionData
      }
    } finally {
      freeWasmHandle(frame)
    }
  }

  /**
   * Clear internal caches.
   */
  clearCache(): void {
    this.parser?.clearCache()
    this.invalidateCaches()
  }

  /**
   * Dispose of resources.
   */
  dispose(): void {
    this.parser?.free()
    this.parser = null
    this.timestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  private emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
  }
}

/**
 * Low-level DVB subtitle parser using WASM.
 * Use this for programmatic access to DVB data without video integration.
 */
export class DvbParser {
  private parser: WasmDvbParserWithFeed | null = null
  private timestamps: Float64Array = new Float64Array(0)
  private endTimestamps: Float64Array = new Float64Array(0)
  private frameCache = new ParserFrameCache()
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private lastTimestampInterval: CachedTimestampInterval | null = null
  private lastCachedRenderIssue: string | null | undefined = undefined
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.DvbParser() as WasmDvbParserWithFeed
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  private invalidateRenderCaches(): void {
    this.frameCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  private invalidateCaches(): void {
    this.invalidateRenderCaches()
    this.cueMetadataCache.clear()
  }

  private readWasmLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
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
      if (added > 0 || previousCount !== this.parser.count) {
        // A new cue can shorten the previous cue's end time, so refresh from there.
        const base = Math.max(0, Math.min(previousCount, this.parser.count) - 1)
        this.timestamps = spliceTimestamps(this.timestamps, base, this.parser.getTimestampsFrom(base))
        this.endTimestamps = spliceTimestamps(this.endTimestamps, base, this.parser.getEndTimestampsFrom(base))
        this.invalidateRenderCaches()
        if (this.parser.count < previousCount) {
          this.cueMetadataCache.clear()
        } else if (previousCount > 0) {
          this.cueMetadataCache.delete(previousCount - 1)
        }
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
      if (count < previousCount) {
        this.cueMetadataCache.clear()
      } else if (count > previousCount && previousCount > 0) {
        this.cueMetadataCache.delete(previousCount - 1)
      }
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  get pendingLen(): number {
    return this.parser?.pendingLen ?? 0
  }

  getTimestamps(): Float64Array {
    return this.timestamps
  }

  getEndTimestamps(): Float64Array {
    return this.endTimestamps
  }

  get count(): number {
    return this.parser?.count ?? 0
  }

  findIndexAtTimestamp(timeSeconds: number): number {
    if (!this.parser) return -1
    const timeMs = timeSeconds * 1000
    const cached = this.lastTimestampInterval
    if (cached && timeMs >= cached.startMs && timeMs < cached.endMs) {
      return cached.index
    }

    const index = this.parser.findIndexAtTimestamp(timeMs)
    if (index >= 0 && index < this.timestamps.length) {
      const startMs = this.timestamps[index]
      const endMs = index < this.endTimestamps.length ? this.endTimestamps[index] : this.parser.getCueEndTime(index)
      this.lastTimestampInterval = startMs >= 0 && startMs < endMs ? { index, startMs, endMs } : null
    } else {
      this.lastTimestampInterval = null
    }
    return index
  }

  getCueEndTime(index: number): number {
    if (!this.parser || index < 0 || index >= this.count) return -1
    return index < this.endTimestamps.length ? this.endTimestamps[index] : this.parser.getCueEndTime(index)
  }

  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const cached = this.frameCache.get(index)
    if (cached.hit) {
      this.lastCachedRenderIssue = cached.issue
      return cached.frame
    }

    this.lastCachedRenderIssue = undefined
    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const issue = this.readWasmLastRenderIssue()
      const warning = warningFromRenderIssue(issue, { format: 'dvb', cueIndex: index })
      if (warning) this.emitWarning(warning)
      this.frameCache.set(index, undefined, issue)
      return undefined
    }

    const converted = this.convertFrame(frame)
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

  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'dvb',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0
    }
  }

  getCueMetadata(
    index: number,
    optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null
  ): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const { includeBounds, hasExplicitFrame, explicitFrame } = resolveCueMetadataArgs(optionsOrFrame)
    const startTime = index < this.timestamps.length ? this.timestamps[index] : this.parser.getCueStartTime(index)
    const endTime = this.getCueEndTime(index)
    const cachedFrame = hasExplicitFrame ? undefined : this.frameCache.peek(index)
    const frame = hasExplicitFrame
      ? (explicitFrame ?? undefined)
      : includeBounds
        ? this.renderAtIndex(index)
        : (cachedFrame ?? undefined)

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: 'dvb',
      startTime,
      endTime,
      duration: Math.max(0, endTime - startTime),
      screenWidth: this.parser.screenWidth,
      screenHeight: this.parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: this.parser.getCueCompositionCount(index),
      compositionState: this.parser.getCuePageState(index)
    }

    if (hasExplicitFrame || includeBounds || cachedFrame !== undefined) {
      setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
    }
    return cueMetadata
  }

  renderAtTimestamp(timeSeconds: number): SubtitleData | undefined {
    const index = this.findIndexAtTimestamp(timeSeconds)
    if (index < 0) return undefined
    return this.renderAtIndex(index)
  }

  renderFrameDataAtIndex(
    index: number,
    options: SubtitleFrameRenderOptions = {}
  ): SubtitleRenderedFrameData | undefined {
    const frame = this.renderAtIndex(index)
    return frame ? (renderFrameData(frame, options) ?? undefined) : undefined
  }

  renderFrameDataAtTimestamp(
    timeSeconds: number,
    options: SubtitleFrameRenderOptions = {}
  ): SubtitleRenderedFrameData | undefined {
    const frame = this.renderAtTimestamp(timeSeconds)
    return frame ? (renderFrameData(frame, options) ?? undefined) : undefined
  }

  private convertFrame(frame: SubtitleFrame): SubtitleData {
    try {
      const compositionData: SubtitleCompositionData[] = []
      const count =
        typeof frame.getCompositionCount === 'function' ? frame.getCompositionCount() : frame.compositionCount

      for (let i = 0; i < count; i++) {
        const width = frame.getCompositionWidth(i)
        const height = frame.getCompositionHeight(i)
        const rgba = frame.getCompositionRgba(i)
        const expectedLength = width * height * 4

        if (rgba.length !== expectedLength || width === 0 || height === 0) {
          this.emitWarning(
            createSubtitleWarning(
              'INVALID_FRAME_DATA',
              'Invalid DVB composition buffer dimensions during frame conversion.',
              {
                format: 'dvb',
                details: {
                  expectedLength,
                  actualLength: rgba.length,
                  width,
                  height
                }
              }
            )
          )
          continue
        }

        compositionData.push({
          pixelData: rgbaToImageData(rgba, width, height),
          x: frame.getCompositionX(i),
          y: frame.getCompositionY(i)
        })
      }

      return {
        width: frame.width,
        height: frame.height,
        compositionData
      }
    } finally {
      freeWasmHandle(frame)
    }
  }

  clearCache(): void {
    this.parser?.clearCache()
    this.invalidateCaches()
  }

  dispose(): void {
    this.parser?.free()
    this.parser = null
    this.timestamps = new Float64Array(0)
    this.endTimestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  private emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
  }
}

/**
 * Low-level VobSub subtitle parser using WASM.
 * Use this for programmatic access to VobSub data without video integration.
 */
export class VobSubParserLowLevel {
  private parser: WasmVobSubParserWithMks | null = null
  private timestamps: Float64Array = new Float64Array(0)
  private frameCache = new ParserFrameCache()
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private lastTimestampInterval: CachedTimestampInterval | null = null
  private lastCachedRenderIssue: string | null | undefined = undefined
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.VobSubParser() as WasmVobSubParserWithMks
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  private invalidateCaches(): void {
    this.frameCache.clear()
    this.cueMetadataCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  private readWasmLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
  }

  loadFromData(idxContent: string, subData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.loadFromData(idxContent, subData)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()

      if (this.timestamps.length === 0 && idxContent.trim().length > 0) {
        throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
          format: 'vobsub'
        })
      }
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub', fallbackCode: 'BAD_IDX' })
    }
  }

  loadFromIdx(idxContent: string): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.loadFromIdx(idxContent)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()

      if (this.timestamps.length === 0 && idxContent.trim().length > 0) {
        throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
          format: 'vobsub'
        })
      }
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub', fallbackCode: 'BAD_IDX' })
    }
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
      this.frameCache.deleteWhere((index, frame) => {
        if (frame === null) return true
        const pos = this.parser?.getCueFilePosition(index) ?? -1
        return pos >= startOffset && pos < endOffset
      })
      this.cueMetadataCache.clear()
      this.lastTimestampInterval = null
      this.lastCachedRenderIssue = undefined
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

  /**
   * Load VobSub from SUB file only.
   */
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
      this.parser.loadFromMks(mksData)
      this.timestamps = this.parser.getTimestamps()
      this.invalidateCaches()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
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
    return this.parser?.count ?? 0
  }

  /**
   * Find the subtitle index for a given timestamp in seconds.
   */
  findIndexAtTimestamp(timeSeconds: number): number {
    if (!this.parser) return -1
    const timeMs = timeSeconds * 1000
    const cached = this.lastTimestampInterval
    if (cached && timeMs >= cached.startMs && timeMs < cached.endMs) {
      return cached.index
    }

    const index = this.parser.findIndexAtTimestamp(timeMs)
    if (index >= 0 && index < this.timestamps.length) {
      const startMs = this.timestamps[index]
      const endMs = this.parser.getCueEndTime(index)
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
    if (!this.parser || index < 0 || index >= this.count) return -1
    return this.parser.getCueEndTime(index)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const cached = this.frameCache.get(index)
    if (cached.hit) {
      this.lastCachedRenderIssue = cached.issue
      return cached.frame
    }

    this.lastCachedRenderIssue = undefined
    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const issue = this.readWasmLastRenderIssue()
      const warning = warningFromRenderIssue(issue, { format: 'vobsub', cueIndex: index })
      if (warning) this.emitWarning(warning)
      // Do not poison the frame cache with transient sparse-range misses.
      if (issue !== 'RANGE_MISSING' && issue !== 'RANGE_TRUNCATED') {
        this.frameCache.set(index, undefined, issue)
      }
      return undefined
    }

    const converted = this.convertFrame(frame)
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

  /** Get parser-level metadata. */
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

  /** Get cue metadata for the given index. */
  getCueMetadata(
    index: number,
    optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null
  ): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const { includeBounds, hasExplicitFrame, explicitFrame } = resolveCueMetadataArgs(optionsOrFrame)
    const startTime = index < this.timestamps.length ? this.timestamps[index] : this.parser.getCueStartTime(index)
    const endTime = this.parser.getCueEndTime(index)
    const duration = startTime >= 0 && endTime >= 0 ? Math.max(0, endTime - startTime) : -1
    const cachedFrame = hasExplicitFrame ? undefined : this.frameCache.peek(index)
    const frame = hasExplicitFrame
      ? (explicitFrame ?? undefined)
      : includeBounds
        ? this.renderAtIndex(index)
        : (cachedFrame ?? undefined)

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: 'vobsub',
      startTime,
      endTime,
      duration,
      screenWidth: this.parser.screenWidth,
      screenHeight: this.parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: frame ? frame.compositionData.length : includeBounds ? 0 : 1,
      language: this.parser.language || null,
      trackId: this.parser.trackId || null,
      filePosition: this.parser.getCueFilePosition(index)
    }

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

  /**
   * Convert WASM frame to SubtitleData.
   */
  private convertFrame(frame: VobSubFrame): SubtitleData {
    try {
      const screenWidth = frame.screenWidth
      const screenHeight = frame.screenHeight
      const width = frame.width
      const height = frame.height

      // Clean empty frame when WASM cropped a fully transparent subtitle.
      if (width === 0 && height === 0 && (typeof frame.getRgbaLen === 'function' ? frame.getRgbaLen() === 0 : true)) {
        return {
          width: screenWidth,
          height: screenHeight,
          compositionData: []
        }
      }

      const rgba = frame.getRgba()
      const expectedLength = width * height * 4

      // Validate buffer size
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
            pixelData: rgbaToImageData(rgba, width, height),
            x: frame.x,
            y: frame.y
          }
        ]
      }
    } finally {
      freeWasmHandle(frame)
    }
  }

  /**
   * Clear internal caches.
   */
  clearCache(): void {
    this.parser?.clearCache()
    this.invalidateCaches()
  }

  /**
   * Enable or disable debanding filter.
   */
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

  /**
   * Check if debanding is enabled.
   */
  get debandEnabled(): boolean {
    return this.parser?.debandEnabled ?? true
  }

  /**
   * Dispose of resources.
   */
  dispose(): void {
    this.parser?.free()
    this.parser = null
    this.timestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  private emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
  }
}

/**
 * Unified subtitle parser that handles PGS, VobSub, and DVB formats.
 */
export class UnifiedSubtitleParser {
  private renderer: WasmSubtitleRendererWithMks | null = null
  private timestamps: Float64Array = new Float64Array(0)
  private frameCache = new ParserFrameCache()
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private lastTimestampInterval: CachedTimestampInterval | null = null
  private lastCachedRenderIssue: string | null | undefined = undefined
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.renderer = new wasm.SubtitleRenderer() as WasmSubtitleRendererWithMks
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  private invalidateCaches(): void {
    this.frameCache.clear()
    this.cueMetadataCache.clear()
    this.lastTimestampInterval = null
    this.lastCachedRenderIssue = undefined
  }

  private readWasmLastRenderIssue(): string | null {
    const issue = this.renderer?.lastRenderIssue?.trim()
    return issue ? issue : null
  }

  /**
   * Load PGS subtitle data.
   */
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

  /**
   * Load VobSub from IDX and SUB data.
   */
  loadVobSub(idxContent: string, subData: Uint8Array): void {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      this.renderer.loadVobSub(idxContent, subData)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()

      if (this.timestamps.length === 0 && idxContent.trim().length > 0) {
        throw createSubtitleDiagnosticError('BAD_IDX', 'IDX metadata did not yield any subtitle timestamps.', {
          format: 'vobsub'
        })
      }
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub', fallbackCode: 'BAD_IDX' })
    }
  }

  /**
   * Load VobSub from SUB file only.
   */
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
      this.renderer.loadVobSubMks(mksData)
      this.timestamps = this.renderer.getTimestamps()
      this.invalidateCaches()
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

    if (format === 'pgs') {
      const data = source.data ?? source.subData
      if (!data) {
        throw createSubtitleDiagnosticError('MISSING_INPUT', 'No binary subtitle data provided for PGS.', {
          format: 'pgs'
        })
      }
      this.loadPgs(data instanceof Uint8Array ? data : new Uint8Array(data))
      return 'pgs'
    }

    if (format === 'dvb') {
      const data = source.data ?? source.subData
      if (!data) {
        throw createSubtitleDiagnosticError('MISSING_INPUT', 'No binary subtitle data provided for DVB.', {
          format: 'dvb'
        })
      }
      this.loadDvb(data instanceof Uint8Array ? data : new Uint8Array(data))
      return 'dvb'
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

  /**
   * Get the current subtitle format.
   */
  get format(): SubtitleFormatName | null {
    const fmt = this.renderer?.format
    if (fmt === 0) return 'pgs'
    if (fmt === 1) return 'vobsub'
    if (fmt === 2) return 'dvb'
    return null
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
    return this.renderer?.count ?? 0
  }

  /**
   * Find the subtitle index for a given timestamp in seconds.
   */
  findIndexAtTimestamp(timeSeconds: number): number {
    if (!this.renderer) return -1
    const timeMs = timeSeconds * 1000
    const cached = this.lastTimestampInterval
    if (cached && timeMs >= cached.startMs && timeMs < cached.endMs) {
      return cached.index
    }

    const index = this.renderer.findIndexAtTimestamp(timeMs)
    if (index >= 0 && index < this.timestamps.length) {
      const startMs = this.timestamps[index]
      const endMs =
        this.format === 'pgs'
          ? index + 1 < this.timestamps.length
            ? this.timestamps[index + 1]
            : Number.POSITIVE_INFINITY
          : this.renderer.getCueEndTime(index)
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
    if (!this.renderer || index < 0 || index >= this.count) return -1
    return this.renderer.getCueEndTime(index)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.renderer) return undefined

    const cached = this.frameCache.get(index)
    if (cached.hit) {
      this.lastCachedRenderIssue = cached.issue
      return cached.frame
    }

    this.lastCachedRenderIssue = undefined
    const result = this.renderer.renderAtIndex(index)
    if (!result) {
      const issue = this.readWasmLastRenderIssue()
      const warning = warningFromRenderIssue(issue, {
        format: this.format ?? undefined,
        cueIndex: index
      })
      if (warning) this.emitWarning(warning)
      this.frameCache.set(index, undefined, issue)
      return undefined
    }

    const converted = this.convertResult(result)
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

  /** Get parser-level metadata. */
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

  /** Get cue metadata for the given index. */
  getCueMetadata(
    index: number,
    optionsOrFrame?: SubtitleCueMetadataOptions | SubtitleData | null
  ): SubtitleCueMetadata | null {
    if (!this.renderer || !this.format || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const { includeBounds, hasExplicitFrame, explicitFrame } = resolveCueMetadataArgs(optionsOrFrame)
    const startTime = index < this.timestamps.length ? this.timestamps[index] : this.renderer.getCueStartTime(index)
    const endTime = this.renderer.getCueEndTime(index)
    const duration = startTime >= 0 && endTime >= 0 ? Math.max(0, endTime - startTime) : -1
    const cachedFrame = hasExplicitFrame ? undefined : this.frameCache.peek(index)
    const frame = hasExplicitFrame
      ? (explicitFrame ?? undefined)
      : includeBounds
        ? this.renderAtIndex(index)
        : (cachedFrame ?? undefined)

    const compositionCount = frame
      ? frame.compositionData.length
      : includeBounds
        ? 0
        : typeof this.renderer.getCueCompositionCount === 'function'
          ? this.renderer.getCueCompositionCount(index)
          : 0

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: this.format,
      startTime,
      endTime,
      duration,
      screenWidth: this.renderer.screenWidth,
      screenHeight: this.renderer.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount,
      language: this.format === 'vobsub' ? this.renderer.language || null : null,
      trackId: this.format === 'vobsub' ? this.renderer.trackId || null : null
    }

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

  /**
   * Convert WASM result to SubtitleData.
   */
  private convertResult(result: RenderResult): SubtitleData {
    try {
      const compositionData: SubtitleCompositionData[] = []

      for (let i = 0; i < result.compositionCount; i++) {
        const rgba = result.getCompositionRgba(i)
        const width = result.getCompositionWidth(i)
        const height = result.getCompositionHeight(i)
        const expectedLength = width * height * 4

        if (width > 0 && height > 0 && rgba.length === expectedLength) {
          compositionData.push({
            pixelData: rgbaToImageData(rgba, width, height),
            x: result.getCompositionX(i),
            y: result.getCompositionY(i)
          })
        } else if (width > 0 && height > 0) {
          this.emitWarning(
            createSubtitleWarning(
              'INVALID_FRAME_DATA',
              'Invalid unified subtitle render buffer dimensions during frame conversion.',
              {
                format: this.format ?? undefined,
                details: {
                  expectedLength,
                  actualLength: rgba.length,
                  width,
                  height
                }
              }
            )
          )
        }
      }

      return {
        width: result.screenWidth,
        height: result.screenHeight,
        compositionData
      }
    } finally {
      freeWasmHandle(result)
    }
  }

  /**
   * Clear internal caches.
   */
  clearCache(): void {
    this.renderer?.clearCache()
    this.invalidateCaches()
  }

  /**
   * Dispose of resources.
   */
  dispose(): void {
    this.renderer?.dispose()
    this.renderer?.free()
    this.renderer = null
    this.timestamps = new Float64Array(0)
    this.invalidateCaches()
  }

  private emitWarning(warning: SubtitleDiagnosticWarning): void {
    this.onWarning?.(warning)

    if (this.debug && !this.onWarning) {
      console.warn(formatSubtitleWarningForConsole(warning), warning.details ?? {})
    }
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
