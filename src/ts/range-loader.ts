import type { AssetFetchStrategy } from './types'

export type { AssetFetchStrategy }

/** Progress event emitted while fetching an asset. */
export interface AssetFetchProgress {
  loaded: number
  total: number | null
  ratio: number | null
  rangeSupported: boolean
  strategy: AssetFetchStrategy
}

/** Options for fetchSubtitleAsset(). */
export interface AssetFetchOptions {
  signal?: AbortSignal
  onProgress?: (progress: AssetFetchProgress) => void
  rangeChunkThreshold?: number
  rangeChunkSize?: number
  /** Opt in to HTTP Range probing and parallel range-chunk downloads (default false: single streaming GET). */
  preferRange?: boolean
  /**
   * Whether to assemble and return the full asset buffer (default true).
   * When false, chunks are delivered solely to `onChunk` and `data` is an empty `Uint8Array(0)`,
   * keeping peak RAM bounded even for 50+ MiB streams.
   */
  assemble?: boolean
  /**
   * Target byte size for coalescing small ReadableStream chunks before invoking `onChunk`
   * (default 256 KiB). The very first chunk is always flushed immediately for low TTFC.
   * Set to 0 to disable coalescing.
   */
  coalesceChunkBytes?: number
  /** Maximum retry attempts on transient network / 5xx / truncated-stream errors (default 3). */
  maxRetries?: number
  /** Base exponential-backoff delay in ms between retries (default 100). */
  retryBaseDelayMs?: number
  /** Maximum concurrent HTTP range requests when `preferRange: true` (default 4). */
  rangeConcurrency?: number
  /** Allow `Range: bytes=<offset>-` resume after a mid-stream connection drop (default true). */
  allowResume?: boolean
  /**
   * Optional callback invoked before restarting a streaming download from byte 0
   * (e.g. if the remote asset changed mid-transfer via ETag/Last-Modified/412/416 mismatch).
   * Streaming consumers using `onChunk` should supply `onReset` to clear partial parser state
   * and avoid double-feeding previously delivered bytes.
   */
  onReset?: () => void | Promise<void>
  headers?: HeadersInit
  /** Maximum asset size in bytes (default 256 MiB). Larger responses are rejected. */
  maxBytes?: number
}

/** Result of probing HTTP range support. */
export interface RangeProbeResult {
  supportsRange: boolean
  size: number | null
  acceptRanges: string | null
  /** ETag reported by the probe response, if present. */
  etag?: string | null
  /** True only when the server actually responded with 206 Partial Content to `bytes=0-0`. */
  confirmedPartial?: boolean
}

/** Options for fetching a single HTTP byte range on demand. */
export interface ByteRangeFetchOptions {
  signal?: AbortSignal
  headers?: HeadersInit
  /** Expected ETag from the initial probe; mismatch triggers fallback. */
  expectedEtag?: string | null
  /** Transient retry count for network errors or 5xx/429 responses (default 2). */
  retries?: number
  /** Base retry delay in milliseconds (default 50). */
  retryDelayMs?: number
}

/** Outcome of fetching a single HTTP byte range on demand. */
export type ByteRangeFetchResult =
  { kind: 'ok'; start: number; data: Uint8Array; etag: string | null } | { kind: 'fallback'; reason: string }

const DEFAULT_RANGE_CHUNK_THRESHOLD = 2 * 1024 * 1024
const DEFAULT_COALESCE_CHUNK_BYTES = 256 * 1024
const DEFAULT_MAX_BYTES = 256 * 1024 * 1024
const DEFAULT_MAX_RETRIES = 3
const DEFAULT_RETRY_BASE_DELAY_MS = 100
const MAX_RETRY_DELAY_MS = 2000
const DEFAULT_RANGE_CONCURRENCY = 4

class NonRetryableFetchError extends Error {
  constructor(message: string, options?: { cause?: unknown }) {
    super(message, options)
    this.name = 'NonRetryableFetchError'
  }
}

class ChunkConsumerError extends Error {
  readonly original: unknown
  constructor(original: unknown) {
    super(original instanceof Error ? original.message : String(original))
    this.name = 'ChunkConsumerError'
    this.original = original
  }
}

function resolveMaxBytes(options: AssetFetchOptions): number {
  const value = options.maxBytes
  return value !== undefined && value >= 0 ? Math.floor(value) : DEFAULT_MAX_BYTES
}

function resolveMaxRetries(options: AssetFetchOptions): number {
  const value = options.maxRetries
  return value !== undefined && Number.isFinite(value) && value >= 0 ? Math.floor(value) : DEFAULT_MAX_RETRIES
}

function resolveRetryBaseDelayMs(options: AssetFetchOptions): number {
  const value = options.retryBaseDelayMs
  return value !== undefined && Number.isFinite(value) && value >= 0 ? value : DEFAULT_RETRY_BASE_DELAY_MS
}

function resolveCoalesceBytes(options: AssetFetchOptions): number {
  const value = options.coalesceChunkBytes
  return value !== undefined && Number.isFinite(value) && value >= 0 ? Math.floor(value) : DEFAULT_COALESCE_CHUNK_BYTES
}

function resolveAdaptiveRangeChunkSize(size: number, explicit?: number): number {
  if (explicit !== undefined && Number.isFinite(explicit) && explicit >= 1) {
    return Math.max(1, Math.floor(explicit))
  }
  if (size <= 4 * 1024 * 1024) return 1024 * 1024
  if (size <= 16 * 1024 * 1024) return 2 * 1024 * 1024
  return 4 * 1024 * 1024
}

function assetTooLarge(size: number, maxBytes: number): NonRetryableFetchError {
  return new NonRetryableFetchError(`Subtitle asset exceeds the ${maxBytes} byte limit (${size} bytes)`)
}

function isAbortError(error: unknown, signal?: AbortSignal): boolean {
  if (signal?.aborted) return true
  return error instanceof Error && error.name === 'AbortError'
}

function isRetryableStatus(status: number): boolean {
  return status === 408 || status === 429 || (status >= 500 && status <= 599)
}

function sleepWithSignal(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) {
    return Promise.reject(signal.reason ?? new DOMException('Aborted', 'AbortError'))
  }
  if (ms <= 0) return Promise.resolve()

  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer)
      reject(signal?.reason ?? new DOMException('Aborted', 'AbortError'))
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort)
      resolve()
    }, ms)
    signal?.addEventListener('abort', onAbort, { once: true })
  })
}

function retryDelayMs(attempt: number, baseMs: number): number {
  return Math.min(MAX_RETRY_DELAY_MS, baseMs * Math.pow(2, Math.max(0, attempt - 1)))
}

/**
 * Exact-allocation byte accumulator that avoids geometric buffer doubling.
 * - With a known `sizeHint`, allocates once up front.
 * - With an unknown size, stores chunk references and performs a single exact-size copy at EOF.
 */
class ChunkAccumulator {
  private exact: Uint8Array | null
  private chunks: Uint8Array[] = []
  length = 0

  constructor(
    private readonly maxBytes: number,
    sizeHint: number | null
  ) {
    this.exact = sizeHint != null && sizeHint >= 0 && sizeHint <= maxBytes ? new Uint8Array(sizeHint) : null
  }

  append(chunk: Uint8Array): void {
    const needed = this.length + chunk.byteLength
    if (needed > this.maxBytes) throw assetTooLarge(needed, this.maxBytes)

    if (this.exact) {
      if (needed <= this.exact.byteLength) {
        this.exact.set(chunk, this.length)
        this.length = needed
        return
      }
      // Stream exceeded declared Content-Length (e.g. transparent decompression): spill to chunk list.
      if (this.length > 0) {
        this.chunks.push(this.exact.subarray(0, this.length))
      }
      this.exact = null
    }

    this.chunks.push(chunk)
    this.length = needed
  }

  toUint8Array(): Uint8Array {
    if (this.exact) {
      return this.length === this.exact.byteLength ? this.exact : this.exact.subarray(0, this.length)
    }
    if (this.chunks.length === 0) return new Uint8Array(0)
    if (this.chunks.length === 1) {
      const single = this.chunks[0]
      this.chunks.length = 0
      return single
    }
    const output = new Uint8Array(this.length)
    let offset = 0
    for (let i = 0; i < this.chunks.length; i++) {
      const chunk = this.chunks[i]
      output.set(chunk, offset)
      offset += chunk.byteLength
    }
    this.chunks.length = 0
    return output
  }
}

/**
 * Coalesces small ReadableStream chunks into larger batches before worker IPC,
 * while always flushing the very first chunk immediately so TTFC stays minimal.
 */
class ChunkCoalescer {
  private pending: Uint8Array[] = []
  private pendingBytes = 0
  private flushedFirst = false

  constructor(
    private readonly targetBytes: number,
    private readonly onChunk: (chunk: Uint8Array, progress: AssetFetchProgress) => void | Promise<void>
  ) {}

  async push(chunk: Uint8Array, progress: AssetFetchProgress): Promise<void> {
    if (chunk.byteLength === 0) return

    // Flush the first chunk immediately for fast Time-to-First-Cue.
    if (!this.flushedFirst || this.targetBytes <= 0) {
      this.flushedFirst = true
      await this.invoke(chunk, progress)
      return
    }

    if (this.pending.length === 0 && chunk.byteLength >= this.targetBytes) {
      await this.invoke(chunk, progress)
      return
    }

    this.pending.push(chunk)
    this.pendingBytes += chunk.byteLength

    if (this.pendingBytes >= this.targetBytes) {
      await this.flush(progress)
    }
  }

  async flush(progress: AssetFetchProgress): Promise<void> {
    if (this.pendingBytes === 0) return
    let batch: Uint8Array
    if (this.pending.length === 1) {
      batch = this.pending[0]
    } else {
      batch = new Uint8Array(this.pendingBytes)
      let offset = 0
      for (let i = 0; i < this.pending.length; i++) {
        const part = this.pending[i]
        batch.set(part, offset)
        offset += part.byteLength
      }
    }
    this.pending.length = 0
    this.pendingBytes = 0
    await this.invoke(batch, progress)
  }

  reset(): void {
    this.pending.length = 0
    this.pendingBytes = 0
    this.flushedFirst = false
  }

  private async invoke(chunk: Uint8Array, progress: AssetFetchProgress): Promise<void> {
    try {
      await this.onChunk(chunk, progress)
    } catch (error) {
      throw new ChunkConsumerError(error)
    }
  }
}

function makeProgress(
  loaded: number,
  total: number | null,
  rangeSupported: boolean,
  strategy: AssetFetchStrategy
): AssetFetchProgress {
  return {
    loaded,
    total,
    ratio: total && total > 0 ? Math.min(1, loaded / total) : null,
    rangeSupported,
    strategy
  }
}

function parseContentLength(header: string | null): number | null {
  if (!header) return null
  const value = Number(header)
  return Number.isFinite(value) && value >= 0 ? value : null
}

function parseContentRange(header: string | null): { start: number | null; end: number | null; total: number | null } {
  if (!header) return { start: null, end: null, total: null }
  const match = /bytes\s+(?:(\d+)-(\d+)|\*)\/(\d+|\*)/i.exec(header)
  if (!match) return { start: null, end: null, total: null }
  const start = match[1] !== undefined ? parseContentLength(match[1]) : null
  const end = match[2] !== undefined ? parseContentLength(match[2]) : null
  const total = match[3] === '*' ? null : parseContentLength(match[3])
  return { start, end, total }
}

function parseContentRangeTotal(header: string | null): number | null {
  return parseContentRange(header).total
}

function mergeHeaders(base?: HeadersInit, extra?: HeadersInit): Headers {
  const headers = new Headers(base)
  if (extra) {
    const more = new Headers(extra)
    more.forEach((value, key) => headers.set(key, value))
  }
  return headers
}

/** Probe whether a URL accepts HTTP range requests. */
export async function probeRangeSupport(url: string, options: AssetFetchOptions = {}): Promise<RangeProbeResult> {
  const headers = mergeHeaders(options.headers, { Range: 'bytes=0-0' })

  try {
    const response = await fetch(url, {
      method: 'GET',
      headers,
      signal: options.signal
    })

    if (response.status === 206) {
      const size =
        parseContentRangeTotal(response.headers.get('content-range')) ??
        parseContentLength(response.headers.get('content-length'))
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      return {
        supportsRange: true,
        size,
        acceptRanges: response.headers.get('accept-ranges'),
        etag: response.headers.get('etag'),
        confirmedPartial: true
      }
    }

    if (response.ok) {
      const accept = response.headers.get('accept-ranges')
      const size = parseContentLength(response.headers.get('content-length'))
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      return {
        supportsRange: Boolean(accept && accept.toLowerCase() !== 'none'),
        size,
        acceptRanges: accept,
        etag: response.headers.get('etag'),
        confirmedPartial: false
      }
    }
  } catch {
    if (options.signal?.aborted) {
      return { supportsRange: false, size: null, acceptRanges: null, etag: null, confirmedPartial: false }
    }
    /* try HEAD */
  }

  try {
    const head = await fetch(url, {
      method: 'HEAD',
      headers: mergeHeaders(options.headers),
      signal: options.signal
    })
    if (!head.ok) {
      return { supportsRange: false, size: null, acceptRanges: null, etag: null, confirmedPartial: false }
    }
    const accept = head.headers.get('accept-ranges')
    return {
      supportsRange: Boolean(accept && accept.toLowerCase() !== 'none'),
      size: parseContentLength(head.headers.get('content-length')),
      acceptRanges: accept,
      etag: head.headers.get('etag'),
      confirmedPartial: false
    }
  } catch {
    return { supportsRange: false, size: null, acceptRanges: null, etag: null, confirmedPartial: false }
  }
}

/**
 * Fetch an inclusive HTTP byte range `[start, end]` with transient retry,
 * AbortSignal support, ETag consistency check, and clean fallback signaling
 * when a server stops honoring Range requests.
 */
export async function fetchByteRange(
  url: string,
  start: number,
  end: number,
  options: ByteRangeFetchOptions = {}
): Promise<ByteRangeFetchResult> {
  const safeStart = Math.max(0, Math.floor(start))
  const safeEnd = Math.max(safeStart, Math.floor(end))
  const expectedLen = safeEnd - safeStart + 1
  const maxRetries = Math.max(0, Math.floor(options.retries ?? 2))
  const baseDelay = Math.max(0, Math.floor(options.retryDelayMs ?? 50))
  const headers = mergeHeaders(options.headers, { Range: `bytes=${safeStart}-${safeEnd}` })

  let lastReason = 'Range request failed'

  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    if (options.signal?.aborted) {
      throw options.signal.reason instanceof Error ? options.signal.reason : new DOMException('Aborted', 'AbortError')
    }

    try {
      const response = await fetch(url, {
        method: 'GET',
        headers,
        signal: options.signal
      })

      if (response.status === 200) {
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        return { kind: 'fallback', reason: 'Server ignored Range header (200 OK)' }
      }

      if (response.status === 416) {
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        return { kind: 'fallback', reason: 'Range Not Satisfiable (416)' }
      }

      if (response.status !== 206) {
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        lastReason = `Unexpected range status ${response.status}`
        if (isRetryableStatus(response.status) && attempt < maxRetries) {
          await sleepWithSignal(baseDelay * (attempt + 1), options.signal)
          continue
        }
        return { kind: 'fallback', reason: lastReason }
      }

      const responseEtag = response.headers.get('etag')
      if (options.expectedEtag && responseEtag && responseEtag !== options.expectedEtag) {
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        return { kind: 'fallback', reason: 'ETag changed during on-demand range loading' }
      }

      const data = await readRangeBody(response, expectedLen)
      if (data.byteLength === 0) {
        lastReason = `Empty range body for bytes=${safeStart}-${safeEnd}`
        if (attempt < maxRetries) {
          await sleepWithSignal(baseDelay * (attempt + 1), options.signal)
          continue
        }
        return { kind: 'fallback', reason: lastReason }
      }

      return { kind: 'ok', start: safeStart, data, etag: responseEtag }
    } catch (error) {
      if (isAbortError(error, options.signal)) {
        throw error
      }
      lastReason = error instanceof Error ? error.message : String(error)
      if (attempt < maxRetries) {
        await sleepWithSignal(baseDelay * (attempt + 1), options.signal)
        continue
      }
      return { kind: 'fallback', reason: lastReason }
    }
  }

  return { kind: 'fallback', reason: lastReason }
}

/** Read a range response body, keeping at most `limit` bytes. */
async function readRangeBody(response: Response, limit: number): Promise<Uint8Array> {
  if (!response.body || typeof response.body.getReader !== 'function') {
    const buffer = new Uint8Array(await response.arrayBuffer())
    return buffer.byteLength > limit ? buffer.subarray(0, limit) : buffer
  }

  const reader = response.body.getReader()
  const output = new Uint8Array(limit)
  let loaded = 0
  while (loaded < limit) {
    const { done, value } = await reader.read()
    if (done) break
    if (!value) continue
    const take = Math.min(value.byteLength, limit - loaded)
    output.set(value.subarray(0, take), loaded)
    loaded += take
  }
  if (loaded >= limit) {
    try {
      await reader.cancel()
    } catch {
      /* ignore */
    }
  }
  return loaded === limit ? output : output.subarray(0, loaded)
}

async function fetchStreamingWithResume(
  url: string,
  options: AssetFetchOptions,
  knownSize: number | null,
  initialRangeSupported: boolean,
  onChunk?: (chunk: Uint8Array, progress: AssetFetchProgress) => void | Promise<void>
): Promise<{
  data: Uint8Array
  byteLength: number
  strategy: AssetFetchStrategy
  rangeSupported: boolean
  total: number | null
}> {
  const assemble = options.assemble !== false
  const maxBytes = resolveMaxBytes(options)
  const maxRetries = resolveMaxRetries(options)
  const retryBaseDelayMs = resolveRetryBaseDelayMs(options)
  const allowResume = options.allowResume !== false
  const coalescer = onChunk ? new ChunkCoalescer(resolveCoalesceBytes(options), onChunk) : null

  let rangeSupported = initialRangeSupported
  let canResume = allowResume
  let expectedTotal: number | null = knownSize
  let initialEtag: string | null = null
  let initialLastModified: string | null = null
  let accumulator: ChunkAccumulator | null = null
  let loaded = 0
  let lastStrategy: AssetFetchStrategy = 'stream'
  let retriesUsed = 0
  let maxReportedLoaded = -1

  const emitProgressOnce = (progress: AssetFetchProgress, force = false): void => {
    if (!options.onProgress) return
    // Guarantee monotonic progress even across a restart-from-0 recovery.
    if (progress.loaded < maxReportedLoaded) return
    if (!force && progress.loaded === maxReportedLoaded) return
    maxReportedLoaded = progress.loaded
    options.onProgress(progress)
  }

  const restartFromZero = async (reason: string): Promise<void> => {
    if ((onChunk && !options.onReset) || retriesUsed >= maxRetries) {
      throw new NonRetryableFetchError(reason)
    }
    retriesUsed += 1
    await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
    if (options.onReset) {
      try {
        await options.onReset()
      } catch (error) {
        throw new ChunkConsumerError(error)
      }
    }
    loaded = 0
    expectedTotal = knownSize
    initialEtag = null
    initialLastModified = null
    accumulator = null
    coalescer?.reset()
    canResume = allowResume
  }

  while (true) {
    if (options.signal?.aborted) {
      throw options.signal.reason ?? new DOMException('Aborted', 'AbortError')
    }

    const attemptingResume = loaded > 0 && canResume
    const headers = attemptingResume
      ? mergeHeaders(options.headers, { Range: `bytes=${loaded}-` })
      : mergeHeaders(options.headers)

    let response: Response
    try {
      response = await fetch(url, {
        method: 'GET',
        headers,
        signal: options.signal
      })
    } catch (error) {
      if (isAbortError(error, options.signal) || retriesUsed >= maxRetries) {
        throw error
      }
      retriesUsed += 1
      await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
      continue
    }

    if (response.status === 416) {
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      if (expectedTotal != null && loaded >= expectedTotal) {
        break
      }
      if (loaded > 0) {
        try {
          await restartFromZero(`Range not satisfiable at offset ${loaded} (HTTP 416)`)
        } catch (error) {
          if (error instanceof ChunkConsumerError) throw error.original
          throw error
        }
        continue
      }
      throw new NonRetryableFetchError('Failed to fetch subtitle: 416')
    }

    if (response.status === 412 && loaded > 0) {
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      try {
        await restartFromZero('Subtitle asset changed on server during resume (HTTP 412)')
      } catch (error) {
        if (error instanceof ChunkConsumerError) throw error.original
        throw error
      }
      continue
    }

    if (!response.ok) {
      const status = response.status
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      if (isRetryableStatus(status) && retriesUsed < maxRetries) {
        retriesUsed += 1
        await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
        continue
      }
      throw new NonRetryableFetchError(`Failed to fetch subtitle: ${status}`)
    }

    const acceptRanges = response.headers.get('accept-ranges')
    if (acceptRanges) {
      if (acceptRanges.toLowerCase() === 'none') {
        canResume = false
      } else {
        rangeSupported = true
      }
    }

    const etag = response.headers.get('etag')
    const lastModified = response.headers.get('last-modified')
    if (loaded === 0) {
      if (etag) initialEtag = etag
      if (lastModified) initialLastModified = lastModified
    } else if (
      (initialEtag && etag && initialEtag !== etag) ||
      (!initialEtag && initialLastModified && lastModified && initialLastModified !== lastModified)
    ) {
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      try {
        await restartFromZero('Subtitle asset changed on server during resume (validator mismatch)')
      } catch (error) {
        if (error instanceof ChunkConsumerError) throw error.original
        throw error
      }
      continue
    }

    let skipBytes = 0
    if (response.status === 206) {
      rangeSupported = true
      const parsedRange = parseContentRange(response.headers.get('content-range'))
      if (parsedRange.total != null) {
        if (loaded > 0 && expectedTotal != null && parsedRange.total !== expectedTotal) {
          try {
            await response.body?.cancel()
          } catch {
            /* ignore */
          }
          try {
            await restartFromZero(
              `Subtitle asset total size changed during resume (${expectedTotal} -> ${parsedRange.total})`
            )
          } catch (error) {
            if (error instanceof ChunkConsumerError) throw error.original
            throw error
          }
          continue
        }
        expectedTotal = parsedRange.total
      } else if (expectedTotal == null) {
        const partLen = parseContentLength(response.headers.get('content-length'))
        if (partLen != null && parsedRange.start != null) {
          expectedTotal = parsedRange.start + partLen
        }
      }
      if (parsedRange.start != null) {
        if (parsedRange.start > loaded) {
          try {
            await response.body?.cancel()
          } catch {
            /* ignore */
          }
          try {
            await restartFromZero(
              `Server returned range starting at ${parsedRange.start} past current offset ${loaded}`
            )
          } catch (error) {
            if (error instanceof ChunkConsumerError) throw error.original
            throw error
          }
          continue
        }
        skipBytes = loaded - parsedRange.start
      }
    } else {
      // Status 200 OK
      const headerTotal = parseContentLength(response.headers.get('content-length'))
      if (loaded > 0 && headerTotal != null && expectedTotal != null && headerTotal !== expectedTotal) {
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        try {
          await restartFromZero(`Subtitle asset size changed on retry (${expectedTotal} -> ${headerTotal})`)
        } catch (error) {
          if (error instanceof ChunkConsumerError) throw error.original
          throw error
        }
        continue
      }
      if (attemptingResume || loaded > 0) {
        // Server ignored Range (or resume was disabled) and restarted from byte 0.
        canResume = false
        skipBytes = loaded
      }
      if (headerTotal != null) {
        expectedTotal = expectedTotal ?? headerTotal
      }
    }

    if (expectedTotal != null && expectedTotal > maxBytes) {
      try {
        await response.body?.cancel()
      } catch {
        /* ignore */
      }
      throw assetTooLarge(expectedTotal, maxBytes)
    }

    if (assemble && !accumulator) {
      accumulator = new ChunkAccumulator(maxBytes, expectedTotal)
    }

    const contentEncoding = response.headers.get('content-encoding')
    const hasEncoding = Boolean(contentEncoding && contentEncoding.toLowerCase() !== 'identity')

    if (!response.body || typeof response.body.getReader !== 'function') {
      lastStrategy = 'basic'
      let buffer: Uint8Array
      try {
        buffer = new Uint8Array(await response.arrayBuffer())
      } catch (error) {
        if (isAbortError(error, options.signal) || retriesUsed >= maxRetries) throw error
        retriesUsed += 1
        await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
        continue
      }

      if (skipBytes > buffer.byteLength) {
        try {
          await restartFromZero(
            `Retry response shorter than already-loaded offset (${buffer.byteLength} < ${skipBytes})`
          )
        } catch (error) {
          if (error instanceof ChunkConsumerError) throw error.original
          throw error
        }
        continue
      }
      const effective = skipBytes > 0 ? buffer.subarray(skipBytes) : buffer
      if (loaded + effective.byteLength > maxBytes) {
        throw assetTooLarge(loaded + effective.byteLength, maxBytes)
      }
      if (effective.byteLength > 0) {
        accumulator?.append(effective)
        loaded += effective.byteLength
        const progress = makeProgress(loaded, expectedTotal ?? loaded, rangeSupported, 'basic')
        if (coalescer) {
          try {
            await coalescer.push(effective, progress)
          } catch (error) {
            if (error instanceof ChunkConsumerError) throw error.original
            throw error
          }
        }
        emitProgressOnce(progress)
      }
      break
    }

    lastStrategy = 'stream'
    const reader = response.body.getReader()
    let streamError: unknown = null
    let receivedThisAttempt = 0

    try {
      while (true) {
        const { done, value } = await reader.read()
        if (done) break
        if (!value || value.byteLength === 0) continue

        let chunk = value instanceof Uint8Array ? value : new Uint8Array(value)
        if (skipBytes > 0) {
          if (chunk.byteLength <= skipBytes) {
            skipBytes -= chunk.byteLength
            continue
          }
          chunk = chunk.subarray(skipBytes)
          skipBytes = 0
        }

        if (loaded + chunk.byteLength > maxBytes) {
          try {
            await reader.cancel()
          } catch {
            /* ignore */
          }
          throw assetTooLarge(loaded + chunk.byteLength, maxBytes)
        }

        accumulator?.append(chunk)
        loaded += chunk.byteLength
        receivedThisAttempt += chunk.byteLength

        const progress = makeProgress(loaded, expectedTotal, rangeSupported, 'stream')
        if (coalescer) {
          await coalescer.push(chunk, progress)
        }
        emitProgressOnce(progress)
      }
    } catch (error) {
      try {
        await reader.cancel()
      } catch {
        /* ignore */
      }
      if (error instanceof ChunkConsumerError) throw error.original
      if (error instanceof NonRetryableFetchError || isAbortError(error, options.signal)) {
        throw error
      }
      streamError = error
    }

    if (streamError) {
      if (retriesUsed >= maxRetries) {
        throw streamError
      }
      retriesUsed += 1
      await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
      continue
    }

    // If a 200-fallback stream ended before reaching our previous byte offset, the asset shrank.
    if (skipBytes > 0) {
      try {
        await restartFromZero(`Retry stream ended before already-loaded offset (${skipBytes} bytes short)`)
      } catch (error) {
        if (error instanceof ChunkConsumerError) throw error.original
        throw error
      }
      continue
    }

    // Check for silently truncated stream when Content-Length was declared and no content-encoding applies.
    if (!hasEncoding && expectedTotal != null && loaded < expectedTotal) {
      if (retriesUsed < maxRetries && (receivedThisAttempt > 0 || loaded > 0)) {
        retriesUsed += 1
        await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), options.signal)
        continue
      }
    }

    break
  }

  const finalTotal = expectedTotal ?? loaded
  const finalProgress = makeProgress(loaded, finalTotal, rangeSupported, lastStrategy)
  if (coalescer) {
    try {
      await coalescer.flush(finalProgress)
    } catch (error) {
      if (error instanceof ChunkConsumerError) throw error.original
      throw error
    }
  }
  emitProgressOnce(finalProgress, maxReportedLoaded !== loaded)

  const data = assemble && accumulator ? accumulator.toUint8Array() : new Uint8Array(0)
  return {
    data,
    byteLength: loaded,
    strategy: lastStrategy,
    rangeSupported,
    total: finalTotal
  }
}

async function fetchRangeSliceWithRetry(
  url: string,
  start: number,
  end: number,
  size: number,
  options: AssetFetchOptions,
  signal: AbortSignal,
  maxRetries: number,
  retryBaseDelayMs: number
): Promise<Uint8Array> {
  const expectedLength = end - start + 1
  let retriesUsed = 0

  while (true) {
    if (signal.aborted) {
      throw signal.reason ?? new DOMException('Aborted', 'AbortError')
    }

    try {
      const response = await fetch(url, {
        method: 'GET',
        headers: mergeHeaders(options.headers, { Range: `bytes=${start}-${end}` }),
        signal
      })

      if (response.status !== 206 && !(response.ok && start === 0 && end >= size - 1)) {
        const status = response.status
        try {
          await response.body?.cancel()
        } catch {
          /* ignore */
        }
        if (isRetryableStatus(status) && retriesUsed < maxRetries) {
          retriesUsed += 1
          await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), signal)
          continue
        }
        throw new NonRetryableFetchError(`Failed to fetch subtitle range ${start}-${end}: ${status}`)
      }

      if (response.status === 206) {
        const parsedRange = parseContentRange(response.headers.get('content-range'))
        if (parsedRange.total != null && parsedRange.total !== size) {
          try {
            await response.body?.cancel()
          } catch {
            /* ignore */
          }
          throw new NonRetryableFetchError(
            `Subtitle asset size changed during range fetch (${size} -> ${parsedRange.total})`
          )
        }
        if (parsedRange.start != null && parsedRange.start !== start) {
          try {
            await response.body?.cancel()
          } catch {
            /* ignore */
          }
          throw new NonRetryableFetchError(`Unexpected range start for bytes=${start}-${end}: got ${parsedRange.start}`)
        }
      }

      // Never buffer more than the requested range, whatever the server sends.
      const buffer = await readRangeBody(response, expectedLength)
      if (buffer.byteLength === 0) {
        throw new Error(`Empty subtitle range response for bytes=${start}-${end}`)
      }
      if (buffer.byteLength < expectedLength) {
        throw new Error(
          `Truncated subtitle range response for bytes=${start}-${end} (${buffer.byteLength}/${expectedLength} bytes)`
        )
      }
      return buffer
    } catch (error) {
      if (error instanceof NonRetryableFetchError || isAbortError(error, signal) || retriesUsed >= maxRetries) {
        throw error
      }
      retriesUsed += 1
      await sleepWithSignal(retryDelayMs(retriesUsed, retryBaseDelayMs), signal)
    }
  }
}

async function fetchByRangeChunks(
  url: string,
  size: number,
  options: AssetFetchOptions,
  onChunk?: (chunk: Uint8Array, progress: AssetFetchProgress) => void | Promise<void>
): Promise<{ data: Uint8Array; byteLength: number }> {
  const maxBytes = resolveMaxBytes(options)
  if (size > maxBytes) throw assetTooLarge(size, maxBytes)

  const assemble = options.assemble !== false
  const chunkSize = resolveAdaptiveRangeChunkSize(size, options.rangeChunkSize)
  const concurrency = Math.max(1, Math.min(8, Math.floor(options.rangeConcurrency ?? DEFAULT_RANGE_CONCURRENCY)))
  const maxRetries = resolveMaxRetries(options)
  const retryBaseDelayMs = resolveRetryBaseDelayMs(options)
  const chunkCount = Math.ceil(size / chunkSize)
  const assembled = assemble ? new Uint8Array(size) : null

  const windowAbort = new AbortController()
  const onParentAbort = () => windowAbort.abort(options.signal?.reason)
  if (options.signal) {
    if (options.signal.aborted) {
      throw options.signal.reason ?? new DOMException('Aborted', 'AbortError')
    }
    options.signal.addEventListener('abort', onParentAbort, { once: true })
  }

  const completed = new Map<number, Uint8Array>()
  const inFlight = new Map<number, Promise<void>>()
  let nextToSchedule = 0
  let nextToDeliver = 0
  let loaded = 0
  let fatalError: unknown = null
  let notifyReady: (() => void) | null = null

  const wake = () => {
    const fn = notifyReady
    notifyReady = null
    fn?.()
  }

  const scheduleMore = () => {
    if (fatalError !== null || windowAbort.signal.aborted) return
    while (nextToSchedule < chunkCount && inFlight.size < concurrency && nextToSchedule < nextToDeliver + concurrency) {
      const idx = nextToSchedule++
      const start = idx * chunkSize
      const end = Math.min(size - 1, start + chunkSize - 1)
      const task = fetchRangeSliceWithRetry(
        url,
        start,
        end,
        size,
        options,
        windowAbort.signal,
        maxRetries,
        retryBaseDelayMs
      ).then(
        (buf) => {
          inFlight.delete(idx)
          completed.set(idx, buf)
          wake()
        },
        (error) => {
          inFlight.delete(idx)
          if (fatalError === null) {
            fatalError = error
            windowAbort.abort(error)
          }
          wake()
        }
      )
      inFlight.set(idx, task)
    }
  }

  try {
    scheduleMore()

    while (nextToDeliver < chunkCount) {
      if (fatalError !== null) throw fatalError

      if (!completed.has(nextToDeliver)) {
        await new Promise<void>((resolve) => {
          notifyReady = resolve
          // Re-check synchronously in case a promise settled before notifyReady was assigned.
          if (fatalError !== null || completed.has(nextToDeliver)) {
            wake()
          }
        })
        continue
      }

      const idx = nextToDeliver
      const buf = completed.get(idx)!
      completed.delete(idx)
      nextToDeliver += 1

      // Keep the pipeline full while delivering the current chunk.
      scheduleMore()

      const start = idx * chunkSize
      let slice: Uint8Array
      if (assembled) {
        assembled.set(buf, start)
        loaded = start + buf.byteLength
        slice = assembled.subarray(start, loaded)
      } else {
        loaded += buf.byteLength
        slice = buf
      }

      const progress = makeProgress(loaded, size, true, 'range-chunks')
      await onChunk?.(slice, progress)
      options.onProgress?.(progress)
    }

    return {
      data: assembled ?? new Uint8Array(0),
      byteLength: loaded
    }
  } catch (error) {
    windowAbort.abort(error)
    throw error
  } finally {
    options.signal?.removeEventListener('abort', onParentAbort)
    // Suppress unhandled rejections on any cancelled sibling requests.
    if (inFlight.size > 0) {
      await Promise.allSettled(inFlight.values())
    }
  }
}

/** Fetch a subtitle asset with streaming-first GET (with Range resume) or explicit parallel range-chunks. */
export async function fetchSubtitleAsset(
  url: string,
  options: AssetFetchOptions = {},
  onChunk?: (chunk: Uint8Array, progress: AssetFetchProgress) => void | Promise<void>
): Promise<{
  data: Uint8Array
  byteLength: number
  strategy: AssetFetchStrategy
  rangeSupported: boolean
  total: number | null
}> {
  const preferRange = options.preferRange === true
  const threshold = options.rangeChunkThreshold ?? DEFAULT_RANGE_CHUNK_THRESHOLD

  let rangeSupported = false
  let knownSize: number | null = null

  if (preferRange) {
    const probe = await probeRangeSupport(url, options)
    rangeSupported = probe.supportsRange
    knownSize = probe.size

    const maxBytes = resolveMaxBytes(options)
    if (knownSize != null && knownSize > maxBytes) {
      throw assetTooLarge(knownSize, maxBytes)
    }

    if (rangeSupported && knownSize != null && knownSize >= threshold) {
      const { data, byteLength } = await fetchByRangeChunks(url, knownSize, options, onChunk)
      return { data, byteLength, strategy: 'range-chunks', rangeSupported: true, total: knownSize }
    }
  }

  return fetchStreamingWithResume(url, options, knownSize, rangeSupported, onChunk)
}

/** Fetch a subtitle asset and decode it as text. */
export async function fetchSubtitleText(url: string, options: AssetFetchOptions = {}): Promise<string> {
  const { data } = await fetchSubtitleAsset(url, {
    ...options,
    rangeChunkThreshold: Number.POSITIVE_INFINITY,
    preferRange: false,
    assemble: true
  })
  return new TextDecoder('utf-8').decode(data)
}
