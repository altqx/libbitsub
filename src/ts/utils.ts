/**
 * Utility functions for libbitsub.
 */

import type {
  AutoSubtitleSource,
  FrameData,
  SubtitleCompositionData,
  SubtitleCueBounds,
  SubtitleData,
  SubtitleFormatName,
  WorkerRendererState
} from './types'
import { isWorkerAvailable } from './worker'

function toBinaryView(binary?: ArrayBuffer | Uint8Array): Uint8Array | null {
  if (binary instanceof Uint8Array) return binary
  if (binary instanceof ArrayBuffer) return new Uint8Array(binary)
  return null
}

function toClampedView(pixels: Uint8Array | Uint8ClampedArray): Uint8ClampedArray {
  if (pixels.buffer instanceof ArrayBuffer) {
    if (pixels instanceof Uint8ClampedArray) return pixels
    return new Uint8ClampedArray(pixels.buffer, pixels.byteOffset, pixels.byteLength)
  }

  const ownedPixels = new Uint8ClampedArray(pixels.byteLength)
  ownedPixels.set(pixels)
  return ownedPixels
}

function looksLikePgsBinary(binary: Uint8Array): boolean {
  return binary.length >= 2 && binary[0] === 0x50 && binary[1] === 0x47
}

const DVB_SYNC_BYTE = 0x0f
const DVB_PAGE_COMPOSITION = 0x10
const DVB_REGION_COMPOSITION = 0x11
const DVB_CLUT_DEFINITION = 0x12
const DVB_OBJECT_DATA = 0x13
const DVB_DISPLAY_DEFINITION = 0x14
const DVB_END_OF_DISPLAY_SET = 0x80
const DVB_STUFFING = 0xff

function isKnownDvbSegmentType(segmentType: number): boolean {
  return (
    segmentType === DVB_PAGE_COMPOSITION ||
    segmentType === DVB_REGION_COMPOSITION ||
    segmentType === DVB_CLUT_DEFINITION ||
    segmentType === DVB_OBJECT_DATA ||
    segmentType === DVB_DISPLAY_DEFINITION ||
    segmentType === DVB_END_OF_DISPLAY_SET ||
    segmentType === DVB_STUFFING
  )
}

function looksLikeDvbPayload(binary: Uint8Array, start = 0): boolean {
  let offset = start

  if (
    binary.length - offset >= 3 &&
    binary[offset] === 0x20 &&
    binary[offset + 1] === 0x00 &&
    binary[offset + 2] === DVB_SYNC_BYTE
  ) {
    offset += 2
  }

  if (offset >= binary.length || binary[offset] !== DVB_SYNC_BYTE) {
    return false
  }

  let known = 0
  while (offset + 6 <= binary.length) {
    if (binary[offset] === DVB_STUFFING) break
    if (binary[offset] !== DVB_SYNC_BYTE) break

    const segmentType = binary[offset + 1]
    const length = (binary[offset + 4] << 8) | binary[offset + 5]
    const total = 6 + length
    if (offset + total > binary.length) break

    if (isKnownDvbSegmentType(segmentType)) {
      known += 1
      if (known >= 2 || segmentType === DVB_PAGE_COMPOSITION) {
        return true
      }
    }

    offset += total
  }

  return known > 0
}

function looksLikeMpegPesDvb(binary: Uint8Array): boolean {
  const limit = Math.min(binary.length - 9, 65_536)

  for (let index = 0; index <= limit; index += 1) {
    if (
      binary[index] !== 0x00 ||
      binary[index + 1] !== 0x00 ||
      binary[index + 2] !== 0x01 ||
      binary[index + 3] !== 0xbd
    ) {
      continue
    }

    const packetLength = (binary[index + 4] << 8) | binary[index + 5]
    const total = 6 + packetLength
    if (index + total > binary.length || total < 9) continue

    const headerDataLength = binary[index + 8]
    const payloadStart = index + 9 + headerDataLength
    if (payloadStart >= index + total) continue

    if (looksLikeDvbPayload(binary.subarray(payloadStart, index + total))) {
      return true
    }
  }

  return false
}

function looksLikeDvbBinary(binary: Uint8Array): boolean {
  if (binary.length >= 10 && binary[0] === 0x44 && binary[1] === 0x56) {
    // "DV" framed dump
    const payloadLen = ((binary[6] << 24) | (binary[7] << 16) | (binary[8] << 8) | binary[9]) >>> 0
    if (payloadLen > 0 && binary.length >= 10 + Math.min(payloadLen, 64)) {
      if (looksLikeDvbPayload(binary.subarray(10))) return true
    }
  }

  if (looksLikeMpegPesDvb(binary)) return true
  return looksLikeDvbPayload(binary)
}

const EBML_HEADER_ID = 0x1a45dfa3
const EBML_DOC_TYPE_ID = 0x4282
const EBML_SEGMENT_ID = 0x18538067
const EBML_TRACKS_ID = 0x1654ae6b
const EBML_TRACK_ENTRY_ID = 0xae
const EBML_TRACK_TYPE_ID = 0x83
const EBML_CODEC_ID = 0x86
const MATROSKA_SUBTITLE_TRACK_TYPE = 0x11
const MATROSKA_VOBSUB_CODEC_ID = 'S_VOBSUB'
const MAX_MKS_PROBE_BYTES = 1 << 20

interface EbmlVint {
  value: number
  length: number
  isUnknownSize: boolean
}

function readEbmlVint(binary: Uint8Array, offset: number, keepMarker: boolean): EbmlVint | null {
  if (offset >= binary.length) return null

  const firstByte = binary[offset]
  if (firstByte === 0) return null

  let mask = 0x80
  let length = 1

  while ((firstByte & mask) === 0) {
    mask >>= 1
    length += 1
    if (mask === 0 || length > 8) return null
  }

  if (offset + length > binary.length) return null

  let isUnknownSize = !keepMarker
  let value = keepMarker ? firstByte : firstByte & (mask - 1)
  for (let index = 1; index < length; index += 1) {
    value = value * 256 + binary[offset + index]
    if (!keepMarker && binary[offset + index] !== 0xff) {
      isUnknownSize = false
    }
  }

  if (!keepMarker && (firstByte & (mask - 1)) !== mask - 1) {
    isUnknownSize = false
  }

  return { value, length, isUnknownSize }
}

function readEbmlElementBounds(
  binary: Uint8Array,
  offset: number,
  limit: number
): { id: number; dataStart: number; dataEnd: number } | null {
  const id = readEbmlVint(binary, offset, true)
  if (!id) return null

  const size = readEbmlVint(binary, offset + id.length, false)
  if (!size) return null

  const dataStart = offset + id.length + size.length
  if (dataStart > limit) return null

  const dataEnd = size.isUnknownSize ? limit : Math.min(dataStart + size.value, limit)

  return { id: id.value, dataStart, dataEnd }
}

function readMatroskaDocType(binary: Uint8Array, limit: number): string | null {
  const header = readEbmlElementBounds(binary, 0, limit)
  if (!header || header.id !== EBML_HEADER_ID) return null

  let offset = header.dataStart
  while (offset < header.dataEnd) {
    const element = readEbmlElementBounds(binary, offset, header.dataEnd)
    if (!element) return null

    if (element.id === EBML_DOC_TYPE_ID) {
      return new TextDecoder('ascii').decode(binary.subarray(element.dataStart, element.dataEnd)).toLowerCase()
    }

    offset = element.dataEnd
  }

  return null
}

function readAscii(binary: Uint8Array, start: number, end: number): string {
  return new TextDecoder('ascii').decode(binary.subarray(start, end))
}

function hasVobSubTrack(binary: Uint8Array, headerEnd: number, limit: number): boolean {
  let offset = headerEnd

  while (offset < limit) {
    const element = readEbmlElementBounds(binary, offset, limit)
    if (!element) return false

    if (element.id === EBML_SEGMENT_ID) {
      return segmentHasVobSubTrack(binary, element.dataStart, element.dataEnd)
    }

    offset = element.dataEnd
  }

  return false
}

function segmentHasVobSubTrack(binary: Uint8Array, start: number, end: number): boolean {
  let offset = start

  while (offset < end) {
    const element = readEbmlElementBounds(binary, offset, end)
    if (!element) return false

    if (element.id === EBML_TRACKS_ID) {
      return tracksContainVobSubTrack(binary, element.dataStart, element.dataEnd)
    }

    offset = element.dataEnd
  }

  return false
}

function tracksContainVobSubTrack(binary: Uint8Array, start: number, end: number): boolean {
  let offset = start

  while (offset < end) {
    const element = readEbmlElementBounds(binary, offset, end)
    if (!element) return false

    if (element.id === EBML_TRACK_ENTRY_ID && trackEntryIsVobSub(binary, element.dataStart, element.dataEnd)) {
      return true
    }

    offset = element.dataEnd
  }

  return false
}

function trackEntryIsVobSub(binary: Uint8Array, start: number, end: number): boolean {
  let offset = start
  let trackType: number | null = null
  let codecId: string | null = null

  while (offset < end) {
    const element = readEbmlElementBounds(binary, offset, end)
    if (!element) return false

    if (element.id === EBML_TRACK_TYPE_ID) {
      trackType = 0
      for (let index = element.dataStart; index < element.dataEnd; index += 1) {
        trackType = trackType * 256 + binary[index]
      }
    } else if (element.id === EBML_CODEC_ID) {
      codecId = readAscii(binary, element.dataStart, element.dataEnd)
    }

    offset = element.dataEnd
  }

  return trackType === MATROSKA_SUBTITLE_TRACK_TYPE && codecId === MATROSKA_VOBSUB_CODEC_ID
}

function looksLikeMksBinary(binary: Uint8Array): boolean {
  const probeLength = Math.min(binary.length, MAX_MKS_PROBE_BYTES)
  if (probeLength < 4) return false

  const docType = readMatroskaDocType(binary, probeLength)
  if (docType !== 'matroska') return false

  const header = readEbmlElementBounds(binary, 0, probeLength)
  if (!header || header.id !== EBML_HEADER_ID) return false

  return hasVobSubTrack(binary, header.dataEnd, probeLength)
}

function looksLikeVobSubBinary(binary: Uint8Array): boolean {
  const limit = Math.min(binary.length - 3, 65536)

  for (let index = 0; index <= limit; index++) {
    if (binary[index] !== 0x00 || binary[index + 1] !== 0x00 || binary[index + 2] !== 0x01) {
      continue
    }

    const streamId = binary[index + 3]
    if (streamId === 0xba || streamId === 0xbd || streamId === 0xbe) {
      return true
    }
  }

  return false
}

/** is Mks Source. */
export function isMksSource(source: Pick<AutoSubtitleSource, 'data' | 'subData' | 'fileName' | 'subUrl'>): boolean {
  const fileHint = [source.fileName, source.subUrl].find(Boolean)?.toLowerCase()
  if (fileHint?.endsWith('.mks')) return true

  const binary = toBinaryView(source.data ?? source.subData)
  return binary ? looksLikeMksBinary(binary) : false
}

/** Binary search for timestamp index. */
export function binarySearchTimestamp(timestamps: Float64Array, timeMs: number): number {
  const len = timestamps.length
  if (len === 0) return -1

  let left = 0
  let right = len - 1
  let result = -1

  while (left <= right) {
    const mid = (left + right) >>> 1
    if (timestamps[mid] <= timeMs) {
      result = mid
      left = mid + 1
    } else {
      right = mid - 1
    }
  }

  return result
}

/** Convert worker frame data to SubtitleData. */
export function convertFrameData(frame: FrameData): SubtitleData {
  const compositionData: SubtitleCompositionData[] = frame.compositions.flatMap((comp) => {
    if (frame.preTrimmed) {
      const clampedPixels = toClampedView(comp.rgba)
      if (comp.width <= 0 || comp.height <= 0 || clampedPixels.length !== comp.width * comp.height * 4) {
        return []
      }
      return {
        pixelData: new ImageData(clampedPixels as Uint8ClampedArray<ArrayBuffer>, comp.width, comp.height),
        x: comp.x,
        y: comp.y
      }
    }

    const trimmed = trimTransparentImageData(comp.rgba, comp.width, comp.height)

    if (!trimmed) return []

    return {
      pixelData: trimmed.pixelData,
      x: comp.x + trimmed.offsetX,
      y: comp.y + trimmed.offsetY
    }
  })

  return { width: frame.width, height: frame.height, compositionData }
}

const IS_LITTLE_ENDIAN = new Uint8Array(new Uint32Array([0x01020304]).buffer)[0] === 0x04

/** trim Transparent Image Data. */
export function trimTransparentImageData(
  pixels: Uint8Array | Uint8ClampedArray,
  width: number,
  height: number
): { pixelData: ImageData; offsetX: number; offsetY: number } | null {
  const clampedPixels = toClampedView(pixels)

  if (width <= 0 || height <= 0 || clampedPixels.length !== width * height * 4) {
    return null
  }

  let minX = width
  let minY = -1
  let maxX = -1
  let maxY = -1
  const maxRightLimit = width - 1

  if (IS_LITTLE_ENDIAN && (clampedPixels.byteOffset & 3) === 0) {
    const u32 = new Uint32Array(clampedPixels.buffer, clampedPixels.byteOffset, width * height)

    // 1. Find minY top-down and initial minX/maxX on that row.
    for (let y = 0; y < height; y++) {
      const rowStart = y * width
      const rowEnd = rowStart + width
      for (let i = rowStart; i < rowEnd; i++) {
        if (u32[i] >= 0x01000000) {
          minY = y
          minX = i - rowStart
          maxX = minX
          for (let j = rowEnd - 1; j > i; j--) {
            if (u32[j] >= 0x01000000) {
              maxX = j - rowStart
              break
            }
          }
          break
        }
      }
      if (minY !== -1) break
    }

    if (minY === -1) {
      return null
    }

    // 2. Find maxY bottom-up and expand minX/maxX on that row.
    maxY = minY
    for (let y = height - 1; y > minY; y--) {
      const rowStart = y * width
      const rowEnd = rowStart + width
      for (let i = rowStart; i < rowEnd; i++) {
        if (u32[i] >= 0x01000000) {
          maxY = y
          const x = i - rowStart
          if (x < minX) minX = x
          if (x > maxX) maxX = x
          for (let j = rowEnd - 1; j > rowStart + maxX; j--) {
            if (u32[j] >= 0x01000000) {
              maxX = j - rowStart
              break
            }
          }
          break
        }
      }
      if (maxY !== minY) break
    }

    // 3. Narrow minX/maxX across middle rows, scanning only outside [minX..maxX].
    for (let y = minY + 1; y < maxY && (minX > 0 || maxX < maxRightLimit); y++) {
      const rowStart = y * width
      for (let x = 0; x < minX; x++) {
        if (u32[rowStart + x] >= 0x01000000) {
          minX = x
          break
        }
      }
      for (let x = maxRightLimit; x > maxX; x--) {
        if (u32[rowStart + x] >= 0x01000000) {
          maxX = x
          break
        }
      }
    }
  } else {
    // Fallback for unaligned byteOffset or big-endian architectures.
    const rowStride = width * 4

    for (let y = 0; y < height; y++) {
      const rowAlphaStart = y * rowStride + 3
      const rowAlphaEnd = rowAlphaStart + rowStride
      for (let i = rowAlphaStart; i < rowAlphaEnd; i += 4) {
        if (clampedPixels[i] !== 0) {
          minY = y
          minX = (i - rowAlphaStart) >> 2
          maxX = minX
          for (let j = rowAlphaEnd - 4; j > i; j -= 4) {
            if (clampedPixels[j] !== 0) {
              maxX = (j - rowAlphaStart) >> 2
              break
            }
          }
          break
        }
      }
      if (minY !== -1) break
    }

    if (minY === -1) {
      return null
    }

    maxY = minY
    for (let y = height - 1; y > minY; y--) {
      const rowAlphaStart = y * rowStride + 3
      const rowAlphaEnd = rowAlphaStart + rowStride
      for (let i = rowAlphaStart; i < rowAlphaEnd; i += 4) {
        if (clampedPixels[i] !== 0) {
          maxY = y
          const x = (i - rowAlphaStart) >> 2
          if (x < minX) minX = x
          if (x > maxX) maxX = x
          for (let j = rowAlphaEnd - 4; j > rowAlphaStart + maxX * 4; j -= 4) {
            if (clampedPixels[j] !== 0) {
              maxX = (j - rowAlphaStart) >> 2
              break
            }
          }
          break
        }
      }
      if (maxY !== minY) break
    }

    for (let y = minY + 1; y < maxY && (minX > 0 || maxX < maxRightLimit); y++) {
      const rowAlphaStart = y * rowStride + 3
      for (let x = 0; x < minX; x++) {
        if (clampedPixels[rowAlphaStart + x * 4] !== 0) {
          minX = x
          break
        }
      }
      for (let x = maxRightLimit; x > maxX; x--) {
        if (clampedPixels[rowAlphaStart + x * 4] !== 0) {
          maxX = x
          break
        }
      }
    }
  }

  if (minX === 0 && minY === 0 && maxX === maxRightLimit && maxY === height - 1) {
    const imageDataPixels = clampedPixels as Uint8ClampedArray<ArrayBuffer>

    return {
      pixelData: new ImageData(imageDataPixels, width, height),
      offsetX: 0,
      offsetY: 0
    }
  }

  const trimmedWidth = maxX - minX + 1
  const trimmedHeight = maxY - minY + 1
  const trimmedPixels = new Uint8ClampedArray(trimmedWidth * trimmedHeight * 4)

  if (trimmedWidth === width) {
    const sourceStart = minY * width * 4
    const sourceEnd = (maxY + 1) * width * 4
    trimmedPixels.set(clampedPixels.subarray(sourceStart, sourceEnd))
  } else {
    const trimmedRowBytes = trimmedWidth * 4
    for (let y = 0; y < trimmedHeight; y++) {
      const sourceStart = ((minY + y) * width + minX) * 4
      trimmedPixels.set(clampedPixels.subarray(sourceStart, sourceStart + trimmedRowBytes), y * trimmedRowBytes)
    }
  }

  return {
    pixelData: new ImageData(trimmedPixels, trimmedWidth, trimmedHeight),
    offsetX: minX,
    offsetY: minY
  }
}

/** Calculate the bounding box for a subtitle frame. */
export function getSubtitleBounds(data: SubtitleData): SubtitleCueBounds | null {
  if (data.compositionData.length === 0) return null

  let minX = Number.POSITIVE_INFINITY
  let minY = Number.POSITIVE_INFINITY
  let maxX = Number.NEGATIVE_INFINITY
  let maxY = Number.NEGATIVE_INFINITY

  for (const comp of data.compositionData) {
    minX = Math.min(minX, comp.x)
    minY = Math.min(minY, comp.y)
    maxX = Math.max(maxX, comp.x + comp.pixelData.width)
    maxY = Math.max(maxY, comp.y + comp.pixelData.height)
  }

  if (!Number.isFinite(minX) || !Number.isFinite(minY) || !Number.isFinite(maxX) || !Number.isFinite(maxY)) {
    return null
  }

  return {
    x: minX,
    y: minY,
    width: Math.max(0, maxX - minX),
    height: Math.max(0, maxY - minY)
  }
}

/** Byte budget for decoded frames held by a renderer's frame cache. */
export const FRAME_CACHE_BYTE_LIMIT = 128 * 1024 * 1024

function frameByteLength(frame: SubtitleData | null | undefined): number {
  if (!frame) return 0
  let bytes = 0
  for (const composition of frame.compositionData) bytes += composition.pixelData.data.byteLength
  return bytes
}

/** Frame cache that keeps a running total of decoded pixel bytes. */
export class FrameCache extends Map<number, SubtitleData | null> {
  bytes = 0

  override set(key: number, value: SubtitleData | null): this {
    if (super.has(key)) this.bytes -= frameByteLength(super.get(key))
    super.set(key, value)
    this.bytes += frameByteLength(value)
    return this
  }

  override delete(key: number): boolean {
    if (super.has(key)) this.bytes -= frameByteLength(super.get(key))
    return super.delete(key)
  }

  override clear(): void {
    this.bytes = 0
    super.clear()
  }

  /** Move an existing entry to the most-recently-used position without recounting bytes. */
  touch(key: number): void {
    if (!super.has(key)) return
    const value = super.get(key)!
    super.delete(key)
    super.set(key, value)
  }
}

function cachedFrameBytes(cache: Map<number, SubtitleData | null>): number {
  if (cache instanceof FrameCache) return cache.bytes
  let bytes = 0
  for (const frame of cache.values()) bytes += frameByteLength(frame)
  return bytes
}

function evictCachedFrames(state: WorkerRendererState): void {
  // Evict by count, and by bytes while more than the newest frame remains.
  while (
    state.frameCache.size > state.cacheLimit ||
    (state.frameCache.size > 1 && cachedFrameBytes(state.frameCache) > FRAME_CACHE_BYTE_LIMIT)
  ) {
    const oldestKey = state.frameCache.keys().next().value
    if (oldestKey === undefined) break
    state.frameCache.delete(oldestKey)
    state.renderIssues.delete(oldestKey)
  }
}

/**
 * Replace timestamps from `base` onward with `delta`. The backing buffer grows
 * geometrically, so applying N incremental updates costs O(N) overall.
 */
export function spliceTimestamps(current: Float64Array, base: number, delta: Float64Array): Float64Array {
  const start = Math.min(base, current.length)
  const length = start + delta.length
  let target = current
  if (current.byteOffset !== 0 || current.buffer.byteLength < length * Float64Array.BYTES_PER_ELEMENT) {
    target = new Float64Array(Math.max(length, current.length * 2, 16))
    target.set(current.subarray(0, start))
  }
  const view = new Float64Array(target.buffer, 0, length)
  view.set(delta, start)
  return view
}

/** Retrieve a cached frame and refresh its LRU recency. Returns undefined on cache miss. */
export function getCachedFrame(state: WorkerRendererState, index: number): SubtitleData | null | undefined {
  if (!state.frameCache.has(index)) return undefined
  const value = state.frameCache.get(index) ?? null
  if (state.frameCache instanceof FrameCache) {
    state.frameCache.touch(index)
  } else {
    state.frameCache.delete(index)
    state.frameCache.set(index, value)
  }
  return value
}

/** Store a frame in the cache and evict older entries when the limit is exceeded. */
export function setCachedFrame(
  state: WorkerRendererState,
  index: number,
  frame: SubtitleData | null,
  renderIssue: string | null = null
): void {
  if (state.frameCache.has(index)) {
    state.frameCache.delete(index)
  }

  if (state.renderIssues.has(index)) {
    state.renderIssues.delete(index)
  }

  state.frameCache.set(index, frame)
  state.renderIssues.set(index, renderIssue)

  evictCachedFrames(state)
}

/** Update the frame cache size limit and immediately trim the cache. */
export function setCacheLimit(state: WorkerRendererState, cacheLimit: number): number {
  state.cacheLimit = Math.max(0, Math.floor(cacheLimit))
  evictCachedFrames(state)
  return state.cacheLimit
}

/** Generate a unique worker session ID. */
export function createWorkerSessionId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID()
  }

  return `libbitsub-${Date.now()}-${Math.random().toString(36).slice(2)}`
}

/** Detect the subtitle format from binary content, filenames or URLs. */
export function detectSubtitleFormat(source: AutoSubtitleSource): SubtitleFormatName | null {
  // VobSub almost always ships with an .idx companion.
  if (source.idxContent || source.idxUrl) return 'vobsub'

  const fileHint = [source.fileName, source.subUrl].find(Boolean)?.toLowerCase()
  if (fileHint?.endsWith('.idx')) return 'vobsub'
  if (fileHint?.endsWith('.mks')) return 'vobsub'
  if (fileHint?.endsWith('.sup') || fileHint?.endsWith('.pgs')) return 'pgs'
  if (fileHint?.endsWith('.dvb')) return 'dvb'

  const binary = toBinaryView(source.data ?? source.subData)
  if (!binary) {
    // Bare .sub without bytes cannot be distinguished; prefer VobSub historically.
    if (fileHint?.endsWith('.sub')) return 'vobsub'
    return null
  }

  if (looksLikePgsBinary(binary)) return 'pgs'
  if (looksLikeDvbBinary(binary)) return 'dvb'
  if (looksLikeMksBinary(binary)) return 'vobsub'
  if (looksLikeVobSubBinary(binary)) return 'vobsub'
  if (fileHint?.endsWith('.sub')) return 'vobsub'

  return null
}

/** Create initial worker state. */
export function createWorkerState(): WorkerRendererState {
  return {
    useWorker: isWorkerAvailable(),
    workerReady: false,
    sessionId: null,
    timestamps: new Float64Array(0),
    frameCache: new FrameCache(),
    renderIssues: new Map(),
    pendingRenders: new Map(),
    cacheLimit: 24,
    metadata: null
  }
}
