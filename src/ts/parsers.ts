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
import { detectSubtitleFormat, getSubtitleBounds, isMksSource, spliceTimestamps } from './utils'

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
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.PgsParser() as WasmPgsParserWithFeed
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  load(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const count = this.parser.parse(data)
      this.timestamps = this.parser.getTimestamps()
      this.cueMetadataCache.clear()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'pgs' })
    }
  }

  reset(): void {
    this.parser?.reset()
    this.timestamps = new Float64Array(0)
    this.cueMetadataCache.clear()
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
    return this.parser.findIndexAtTimestamp(timeSeconds * 1000)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const warning = warningFromRenderIssue(this.getLastRenderIssue(), { format: 'pgs', cueIndex: index })
      if (warning) this.emitWarning(warning)
      return undefined
    }

    return this.convertFrame(frame)
  }

  getLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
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
  getCueMetadata(index: number, renderedFrame?: SubtitleData | null): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const startTime = this.parser.getCueStartTime(index)
    const endTime = this.parser.getCueEndTime(index)
    const frame = renderedFrame !== undefined ? renderedFrame : this.renderAtIndex(index)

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

    setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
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
      const count = typeof frame.getCompositionCount === 'function' ? frame.getCompositionCount() : frame.compositionCount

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
    this.cueMetadataCache.clear()
  }

  /**
   * Dispose of resources.
   */
  dispose(): void {
    this.parser?.free()
    this.parser = null
    this.timestamps = new Float64Array(0)
    this.cueMetadataCache.clear()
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
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.DvbParser() as WasmDvbParserWithFeed
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  load(data: Uint8Array): number {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      const count = this.parser.parse(data)
      this.timestamps = this.parser.getTimestamps()
      this.endTimestamps = this.parser.getEndTimestamps()
      this.cueMetadataCache.clear()
      return count
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'dvb' })
    }
  }

  reset(): void {
    this.parser?.reset()
    this.timestamps = new Float64Array(0)
    this.endTimestamps = new Float64Array(0)
    this.cueMetadataCache.clear()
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
      const previousCount = this.parser.count
      const count = this.parser.finishFeed()
      this.timestamps = this.parser.getTimestamps()
      this.endTimestamps = this.parser.getEndTimestamps()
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
    return this.parser.findIndexAtTimestamp(timeSeconds * 1000)
  }

  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const warning = warningFromRenderIssue(this.getLastRenderIssue(), { format: 'dvb', cueIndex: index })
      if (warning) this.emitWarning(warning)
      return undefined
    }

    return this.convertFrame(frame)
  }

  getLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
  }

  getMetadata(): SubtitleParserMetadata {
    return {
      format: 'dvb',
      cueCount: this.count,
      screenWidth: this.parser?.screenWidth ?? 0,
      screenHeight: this.parser?.screenHeight ?? 0
    }
  }

  getCueMetadata(index: number, renderedFrame?: SubtitleData | null): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const startTime = this.parser.getCueStartTime(index)
    const endTime = this.parser.getCueEndTime(index)
    const frame = renderedFrame !== undefined ? renderedFrame : this.renderAtIndex(index)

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

    setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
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
      const count = typeof frame.getCompositionCount === 'function' ? frame.getCompositionCount() : frame.compositionCount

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
    this.cueMetadataCache.clear()
  }

  dispose(): void {
    this.parser?.free()
    this.parser = null
    this.timestamps = new Float64Array(0)
    this.endTimestamps = new Float64Array(0)
    this.cueMetadataCache.clear()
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
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.parser = new wasm.VobSubParser() as WasmVobSubParserWithMks
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  loadFromData(idxContent: string, subData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.loadFromData(idxContent, subData)
      this.timestamps = this.parser.getTimestamps()
      this.cueMetadataCache.clear()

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
      this.cueMetadataCache.clear()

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
      this.cueMetadataCache.clear()
    } catch (error) {
      throw normalizeSubtitleError(error, { format: 'vobsub' })
    }
  }

  get hasSubData(): boolean {
    return this.parser?.hasSubData ?? false
  }

  /**
   * Load VobSub from SUB file only.
   */
  loadFromSubOnly(subData: Uint8Array): void {
    try {
      if (!this.parser) throw new Error('Parser not initialized')
      this.parser.loadFromSubOnly(subData)
      this.timestamps = this.parser.getTimestamps()
      this.cueMetadataCache.clear()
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
      this.cueMetadataCache.clear()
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
    return this.parser.findIndexAtTimestamp(timeSeconds * 1000)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.parser) return undefined

    const frame = this.parser.renderAtIndex(index)
    if (!frame) {
      const warning = warningFromRenderIssue(this.getLastRenderIssue(), { format: 'vobsub', cueIndex: index })
      if (warning) this.emitWarning(warning)
      return undefined
    }

    return this.convertFrame(frame)
  }

  getLastRenderIssue(): string | null {
    const issue = this.parser?.lastRenderIssue?.trim()
    return issue ? issue : null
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
  getCueMetadata(index: number, renderedFrame?: SubtitleData | null): SubtitleCueMetadata | null {
    if (!this.parser || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const startTime = this.parser.getCueStartTime(index)
    const endTime = this.parser.getCueEndTime(index)
    const frame = renderedFrame !== undefined ? renderedFrame : this.renderAtIndex(index)

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: 'vobsub',
      startTime,
      endTime,
      duration: this.parser.getCueDuration(index),
      screenWidth: this.parser.screenWidth,
      screenHeight: this.parser.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: frame?.compositionData.length ?? 0,
      language: this.parser.language || null,
      trackId: this.parser.trackId || null,
      filePosition: this.parser.getCueFilePosition(index)
    }

    setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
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
    this.cueMetadataCache.clear()
  }

  /**
   * Enable or disable debanding filter.
   */
  setDebandEnabled(enabled: boolean): void {
    this.parser?.setDebandEnabled(enabled)
  }

  /**
   * Set debanding threshold (0-255, default: 64).
   */
  setDebandThreshold(threshold: number): void {
    this.parser?.setDebandThreshold(threshold)
  }

  /**
   * Set debanding sample range in pixels (1-64, default: 15).
   */
  setDebandRange(range: number): void {
    this.parser?.setDebandRange(range)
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
    this.cueMetadataCache.clear()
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
  private cueMetadataCache = new Map<number, SubtitleCueMetadata | null>()
  private readonly debug: boolean
  private readonly onWarning?: (warning: SubtitleDiagnosticWarning) => void

  constructor(options: SubtitleDiagnosticsOptions = {}) {
    const wasm = getWasm()
    this.renderer = new wasm.SubtitleRenderer() as WasmSubtitleRendererWithMks
    this.debug = Boolean(options.debug)
    this.onWarning = options.onWarning
  }

  /**
   * Load PGS subtitle data.
   */
  loadPgs(data: Uint8Array): number {
    try {
      if (!this.renderer) throw new Error('Renderer not initialized')
      const count = this.renderer.loadPgs(data)
      this.timestamps = this.renderer.getTimestamps()
      this.cueMetadataCache.clear()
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
      this.cueMetadataCache.clear()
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
      this.cueMetadataCache.clear()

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
      this.cueMetadataCache.clear()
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
      this.cueMetadataCache.clear()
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
    return this.renderer.findIndexAtTimestamp(timeSeconds * 1000)
  }

  /**
   * Render subtitle at the given index.
   */
  renderAtIndex(index: number): SubtitleData | undefined {
    if (!this.renderer) return undefined

    const result = this.renderer.renderAtIndex(index)
    if (!result) {
      const warning = warningFromRenderIssue(this.getLastRenderIssue(), {
        format: this.format ?? undefined,
        cueIndex: index
      })
      if (warning) this.emitWarning(warning)
      return undefined
    }

    return this.convertResult(result)
  }

  getLastRenderIssue(): string | null {
    const issue = this.renderer?.lastRenderIssue?.trim()
    return issue ? issue : null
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
  getCueMetadata(index: number, renderedFrame?: SubtitleData | null): SubtitleCueMetadata | null {
    if (!this.renderer || !this.format || index < 0 || index >= this.count) return null
    const cached = getBoundedCueMetadata(this.cueMetadataCache, index)
    if (cached !== undefined) return cached

    const startTime = this.renderer.getCueStartTime(index)
    const endTime = this.renderer.getCueEndTime(index)
    const frame = renderedFrame !== undefined ? renderedFrame : this.renderAtIndex(index)

    const cueMetadata: SubtitleCueMetadata = {
      index,
      format: this.format,
      startTime,
      endTime,
      duration: this.renderer.getCueDuration(index),
      screenWidth: this.renderer.screenWidth,
      screenHeight: this.renderer.screenHeight,
      bounds: frame ? getSubtitleBounds(frame) : null,
      compositionCount: frame?.compositionData.length ?? 0,
      language: this.format === 'vobsub' ? this.renderer.language || null : null,
      trackId: this.format === 'vobsub' ? this.renderer.trackId || null : null
    }

    setBoundedCueMetadata(this.cueMetadataCache, index, cueMetadata)
    return cueMetadata
  }

  /**
   * Render subtitle at the given timestamp in seconds.
   */
  renderAtTimestamp(timeSeconds: number): SubtitleData | undefined {
    if (!this.renderer) return undefined

    const result = this.renderer.renderAtTimestamp(timeSeconds)
    if (!result) return undefined

    return this.convertResult(result)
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
    this.cueMetadataCache.clear()
  }

  /**
   * Dispose of resources.
   */
  dispose(): void {
    this.renderer?.dispose()
    this.renderer?.free()
    this.renderer = null
    this.timestamps = new Float64Array(0)
    this.cueMetadataCache.clear()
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
      getCueMetadata: (index) => parser.getCueMetadata(index),
      getLastRenderIssue: () => parser.getLastRenderIssue(),
      clearCache: () => parser.clearCache(),
      dispose: () => parser.dispose()
    }
  } catch (error) {
    parser.dispose()
    throw error
  }
}
