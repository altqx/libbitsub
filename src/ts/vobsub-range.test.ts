import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

import type { SubtitleDiagnosticWarning, WorkerRequest } from './types'
import { initWasm, getWasm } from './wasm'

type RendererModule = typeof import('./renderers')
type WorkerModule = typeof import('./worker')
type ParsersModule = typeof import('./parsers')

const originalWorker = globalThis.Worker
const originalWindow = globalThis.window
const originalDocument = globalThis.document
const originalResizeObserver = globalThis.ResizeObserver
const originalRequestAnimationFrame = globalThis.requestAnimationFrame
const originalCancelAnimationFrame = globalThis.cancelAnimationFrame
const originalImageData = globalThis.ImageData

const fixtureDir = join(import.meta.dir, '../../crates/core/src/testfiles')
const fixtureIdx = readFileSync(join(fixtureDir, 'vobsub.idx'), 'utf8')
const fixtureSub = new Uint8Array(readFileSync(join(fixtureDir, 'vobsub.sub')))
const fixtureIdxBytes = new TextEncoder().encode(fixtureIdx)

// Note: crates/core/src/testfiles/vobsub.sub is 1,116,160 bytes (> 1 MiB threshold),
// so it naturally activates on-demand range mode on range-capable servers.

let renderers: RendererModule
let workerModule: WorkerModule
let parsersModule: ParsersModule

let lastDrawnPixels: Uint8ClampedArray | null = null
let onDraw: (() => void) | null = null

const mockCtx = {
  globalAlpha: 1,
  clearRect() {},
  save() {},
  restore() {},
  putImageData(img: { data: Uint8ClampedArray }) {
    lastDrawnPixels = new Uint8ClampedArray(img.data)
  },
  drawImage() {
    onDraw?.()
  }
}

/** In-process worker shim backed by the real WASM VobSubParser to exercise full worker protocol. */
class RealWasmFakeWorker {
  static requests: WorkerRequest[] = []
  private parsers = new Map<string, InstanceType<ReturnType<typeof getWasm>['VobSubParser']>>()

  onmessage: ((event: MessageEvent) => void) | null = null
  onerror: ((event: ErrorEvent) => void) | null = null

  constructor(..._args: unknown[]) {}

  postMessage(message: WorkerRequest & { _id: number }): void {
    RealWasmFakeWorker.requests.push(message)
    const reply = (response: object) =>
      queueMicrotask(() => this.onmessage?.({ data: { _id: message._id, ...response } } as MessageEvent))

    try {
      const wasm = getWasm()
      switch (message.type) {
        case 'init':
          reply({ type: 'initComplete', success: true })
          break
        case 'loadVobSubIdx': {
          this.parsers.get(message.sessionId)?.free()
          const parser = new wasm.VobSubParser()
          parser.loadFromIdx(message.idxContent)
          this.parsers.set(message.sessionId, parser)
          reply({
            type: 'vobSubProgress',
            count: parser.count,
            partial: true,
            hasSubData: parser.hasSubData,
            metadata: {
              format: 'vobsub',
              cueCount: parser.count,
              screenWidth: parser.screenWidth,
              screenHeight: parser.screenHeight,
              language: parser.language,
              trackId: parser.trackId,
              hasIdxMetadata: parser.hasIdxMetadata
            },
            timestamps: parser.getTimestamps(),
            filePositions: parser.getCueFilePositions()
          })
          break
        }
        case 'setVobSubTotalSize': {
          const parser = this.parsers.get(message.sessionId)
          if (!parser) {
            reply({ type: 'error', message: 'Missing parser' })
            break
          }
          parser.setSubTotalSize(message.totalBytes)
          reply({ type: 'vobSubTotalSizeSet' })
          break
        }
        case 'addVobSubSubRange': {
          const parser = this.parsers.get(message.sessionId)
          if (!parser) {
            reply({ type: 'error', message: 'Missing parser' })
            break
          }
          parser.addSubRange(message.startOffset, new Uint8Array(message.data))
          const refinedIndices: number[] = []
          const refinedEndTimes: number[] = []
          if (typeof message.cueStartIndex === 'number' && typeof message.cueEndIndex === 'number') {
            for (let i = message.cueStartIndex; i <= message.cueEndIndex && i < parser.count; i++) {
              if (parser.hasSubRangeForCue(i)) {
                refinedIndices.push(i)
                refinedEndTimes.push(parser.getCueEndTime(i))
              }
            }
          }
          reply({
            type: 'vobSubRangeAdded',
            sparseBytesLoaded: parser.sparseBytesLoaded,
            refinedIndices: new Uint32Array(refinedIndices),
            refinedEndTimes: new Float64Array(refinedEndTimes)
          })
          break
        }
        case 'attachVobSubData': {
          const parser = this.parsers.get(message.sessionId)
          if (!parser) {
            reply({ type: 'error', message: 'Missing parser' })
            break
          }
          parser.attachSubData(new Uint8Array(message.subData))
          reply({
            type: 'vobSubProgress',
            count: parser.count,
            partial: false,
            hasSubData: parser.hasSubData,
            metadata: {
              format: 'vobsub',
              cueCount: parser.count,
              screenWidth: parser.screenWidth,
              screenHeight: parser.screenHeight,
              language: parser.language,
              trackId: parser.trackId,
              hasIdxMetadata: parser.hasIdxMetadata
            },
            timestamps: parser.getTimestamps()
          })
          break
        }
        case 'getVobSubTimestamps': {
          const parser = this.parsers.get(message.sessionId)
          const timestamps = parser ? parser.getTimestamps() : new Float64Array(0)
          const endTimestamps = new Float64Array(timestamps.length)
          if (parser) {
            for (let i = 0; i < timestamps.length; i++) endTimestamps[i] = parser.getCueEndTime(i)
          }
          reply({ type: 'vobSubTimestamps', timestamps, endTimestamps })
          break
        }
        case 'renderVobSubAtIndex': {
          const parser = this.parsers.get(message.sessionId)
          if (!parser) {
            reply({ type: 'vobSubFrame', frame: null })
            break
          }
          const frame = parser.renderAtIndex(message.index)
          const renderIssue = parser.lastRenderIssue || ''
          if (!frame) {
            reply({ type: 'vobSubFrame', frame: null, renderIssue })
            break
          }
          const rgba = frame.getRgba()
          const screenWidth = frame.screenWidth
          const screenHeight = frame.screenHeight
          const compositions =
            frame.width > 0 && frame.height > 0 && rgba.length === frame.width * frame.height * 4
              ? [{ rgba, x: frame.x, y: frame.y, width: frame.width, height: frame.height }]
              : []
          frame.free()
          reply({
            type: 'vobSubFrame',
            frame: { width: screenWidth, height: screenHeight, compositions, preTrimmed: true },
            renderIssue
          })
          break
        }
        case 'clearVobSubCache':
          this.parsers.get(message.sessionId)?.clearCache()
          reply({ type: 'cleared' })
          break
        case 'disposeVobSub':
          this.parsers.get(message.sessionId)?.free()
          this.parsers.delete(message.sessionId)
          reply({ type: 'disposed' })
          break
        default:
          reply({ type: 'ok' })
      }
    } catch (error) {
      reply({ type: 'error', message: error instanceof Error ? error.message : String(error) })
    }
  }

  terminate(): void {
    for (const p of this.parsers.values()) p.free()
    this.parsers.clear()
  }
}

interface MockVideo extends HTMLVideoElement {
  emit(type: string): void
}

function createVideo(initialTime: number): MockVideo {
  const listeners = new Map<string, Set<() => void>>()
  const parent = {
    style: {} as CSSStyleDeclaration,
    appendChild(canvas: { parentElement: unknown; parentNode: unknown }) {
      canvas.parentElement = parent
      canvas.parentNode = parent
    },
    removeChild(canvas: { parentElement: unknown; parentNode: unknown }) {
      canvas.parentElement = null
      canvas.parentNode = null
    }
  }
  return {
    currentTime: initialTime,
    paused: true,
    ended: false,
    videoWidth: 720,
    videoHeight: 480,
    parentElement: parent,
    addEventListener(type: string, fn: () => void) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(fn)
    },
    removeEventListener(type: string, fn: () => void) {
      listeners.get(type)?.delete(fn)
    },
    emit(type: string) {
      for (const fn of listeners.get(type) ?? []) fn()
    },
    getBoundingClientRect: () => ({ x: 0, y: 0, width: 720, height: 480 })
  } as unknown as MockVideo
}

async function waitForCondition(predicate: () => boolean, timeoutMs = 5000): Promise<void> {
  if (predicate()) return
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      onDraw = null
      clearInterval(poll)
      reject(new Error(`Timed out after ${timeoutMs}ms`))
    }, timeoutMs)
    const check = () => {
      if (predicate()) {
        onDraw = null
        clearTimeout(timer)
        clearInterval(poll)
        resolve()
      }
    }
    const poll = setInterval(check, 5)
    onDraw = check
  })
}

interface TestServerBehavior {
  supportRange: boolean
  ignoreRangeAfterProbe: boolean
  failNextRanges: number
  etag: string
  changeEtagAfterProbe: boolean
  delayRangeMs: number
  rangeRequests: string[]
  fullGetCount: number
  wireBytes: number
  abortedRangeSeen: boolean
}

let server: ReturnType<typeof Bun.serve>
let baseUrl: string
const behavior: TestServerBehavior = {
  supportRange: true,
  ignoreRangeAfterProbe: false,
  failNextRanges: 0,
  etag: '"vobsub-test-v1"',
  changeEtagAfterProbe: false,
  delayRangeMs: 0,
  rangeRequests: [],
  fullGetCount: 0,
  wireBytes: 0,
  abortedRangeSeen: false
}

function resetBehavior(overrides: Partial<TestServerBehavior> = {}): void {
  Object.assign(behavior, {
    supportRange: true,
    ignoreRangeAfterProbe: false,
    failNextRanges: 0,
    etag: '"vobsub-test-v1"',
    changeEtagAfterProbe: false,
    delayRangeMs: 0,
    rangeRequests: [],
    fullGetCount: 0,
    wireBytes: 0,
    abortedRangeSeen: false,
    ...overrides
  })
}

let refTimestamps: Float64Array
let refCue0EndTime: number
let refCue0Pixels: Uint8ClampedArray
let refLastIdx: number
let refLastEndTime: number
let refLastPixels: Uint8ClampedArray

beforeAll(async () => {
  await initWasm()

  Object.assign(globalThis, {
    Worker: undefined,
    window: {
      devicePixelRatio: 1,
      location: { origin: 'http://127.0.0.1' },
      addEventListener() {},
      removeEventListener() {},
      getComputedStyle: () => ({ position: 'static' })
    },
    document: {
      createElement: (tag: string) => {
        if (tag !== 'canvas') throw new Error(`Unexpected tag: ${tag}`)
        return {
          width: 0,
          height: 0,
          style: {},
          parentElement: null,
          parentNode: null,
          getContext: (kind: string) => (kind === '2d' ? mockCtx : null)
        }
      }
    },
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    requestAnimationFrame: (cb: FrameRequestCallback) => setTimeout(() => cb(performance.now()), 16),
    cancelAnimationFrame: (id: number) => clearTimeout(id),
    ImageData: class {
      constructor(
        public data: Uint8ClampedArray,
        public width: number,
        public height: number
      ) {}
    }
  })

  workerModule = await import('./worker')
  workerModule.resetWorkerForTests()
  renderers = await import('./renderers')
  parsersModule = await import('./parsers')

  const refParser = new parsersModule.VobSubParserLowLevel()
  refParser.loadFromData(fixtureIdx, fixtureSub)
  refTimestamps = refParser.getTimestamps()
  refLastIdx = refParser.count - 1
  refCue0EndTime = refParser.getCueEndTime(0)
  refCue0Pixels = new Uint8ClampedArray(refParser.renderAtIndex(0)!.compositionData[0].pixelData.data)
  refLastEndTime = refParser.getCueEndTime(refLastIdx)
  refLastPixels = new Uint8ClampedArray(refParser.renderAtIndex(refLastIdx)!.compositionData[0].pixelData.data)
  refParser.dispose()

  server = Bun.serve({
    port: 0,
    async fetch(req) {
      const url = new URL(req.url)
      if (url.pathname === '/test.idx') {
        behavior.wireBytes += fixtureIdxBytes.byteLength
        return new Response(fixtureIdxBytes, {
          status: 200,
          headers: { 'Content-Length': String(fixtureIdxBytes.byteLength) }
        })
      }

      if (url.pathname === '/test.sub') {
        const range = req.headers.get('range')
        if (behavior.supportRange && range) {
          const isProbe = range === 'bytes=0-0'
          if (!isProbe) {
            behavior.rangeRequests.push(range)
            if (behavior.delayRangeMs > 0) {
              req.signal.addEventListener('abort', () => {
                behavior.abortedRangeSeen = true
              })
              await Bun.sleep(behavior.delayRangeMs)
            }
            if (behavior.failNextRanges > 0) {
              behavior.failNextRanges--
              return new Response('Transient error', { status: 503 })
            }
            if (behavior.ignoreRangeAfterProbe) {
              behavior.fullGetCount++
              behavior.wireBytes += fixtureSub.byteLength
              return new Response(fixtureSub, {
                status: 200,
                headers: { 'Content-Length': String(fixtureSub.byteLength) }
              })
            }
          }

          const m = /bytes=(\d+)-(\d*)/.exec(range)
          if (m) {
            const start = Number(m[1])
            const end = m[2] ? Math.min(fixtureSub.byteLength - 1, Number(m[2])) : fixtureSub.byteLength - 1
            const slice = fixtureSub.subarray(start, end + 1)
            behavior.wireBytes += slice.byteLength
            const etag = !isProbe && behavior.changeEtagAfterProbe ? '"vobsub-test-v2"' : behavior.etag
            return new Response(slice, {
              status: 206,
              headers: {
                'Accept-Ranges': 'bytes',
                'Content-Range': `bytes ${start}-${end}/${fixtureSub.byteLength}`,
                'Content-Length': String(slice.byteLength),
                ETag: etag
              }
            })
          }
        }

        behavior.fullGetCount++
        behavior.wireBytes += fixtureSub.byteLength
        return new Response(fixtureSub, {
          status: 200,
          headers: {
            'Content-Length': String(fixtureSub.byteLength),
            'Accept-Ranges': behavior.supportRange ? 'bytes' : 'none'
          }
        })
      }

      return new Response('Not found', { status: 404 })
    }
  })
  baseUrl = `http://127.0.0.1:${server.port}`
})

afterAll(() => {
  server?.stop()
  workerModule?.resetWorkerForTests()
  Object.assign(globalThis, {
    Worker: originalWorker,
    window: originalWindow,
    document: originalDocument,
    ResizeObserver: originalResizeObserver,
    requestAnimationFrame: originalRequestAnimationFrame,
    cancelAnimationFrame: originalCancelAnimationFrame,
    ImageData: originalImageData
  })
})

describe('VobSub IDX-guided on-demand HTTP Range loading', () => {
  test('main-thread mode loads first cue and seeks to final cue with minimal bytes and bit-exact pixels', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior()
    lastDrawnPixels = null

    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true
    })

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )

    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(1)
    expect(behavior.wireBytes).toBeLessThan(fixtureSub.byteLength / 3)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    expect(renderer.getCueMetadata(0)?.endTime).toBe(refCue0EndTime)

    // Random seek to final cue (EOF boundary)
    lastDrawnPixels = null
    const lastSec = refTimestamps[refLastIdx] / 1000 + 0.05
    video.currentTime = lastSec
    video.emit('seeked')
    renderer.renderAtMediaTime(lastSec)

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === refLastIdx
    )

    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(2)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refLastPixels))
    expect(renderer.getCueMetadata(refLastIdx)?.endTime).toBe(refLastEndTime)

    renderer.dispose()
  })

  test('worker mode activates on-demand range loading, deduplicates concurrent cues, and refines cueEnds', async () => {
    globalThis.Worker = RealWasmFakeWorker as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    RealWasmFakeWorker.requests = []
    resetBehavior()
    lastDrawnPixels = null

    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true
    })

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )

    // Prefetch cues 0..5 simultaneously — all live inside the already-fetched 256 KiB window!
    await renderer.prefetchRange(0, 5)

    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    expect(renderer.getCueMetadata(0)?.endTime).toBe(refCue0EndTime)
    expect(RealWasmFakeWorker.requests.some((r) => r.type === 'addVobSubSubRange')).toBe(true)

    renderer.dispose()
    workerModule.resetWorkerForTests()
    globalThis.Worker = undefined as unknown as typeof Worker
  })

  test('coalesced window deduplication fires only 1 HTTP Range request for concurrent overlapping cues', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior({ delayRangeMs: 25 })

    // Start at t=0 (before cue 0 at 48.5s) so no upfront fetch fires before our concurrent test
    const video = createVideo(0)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true
    })
    await (renderer as unknown as { initPromise: Promise<void> }).initPromise

    // Trigger 4 cues inside the same first 256 KiB window concurrently
    const r = renderer as unknown as {
      renderAtIndex(i: number): unknown
      state: { pendingRenders: Map<number, Promise<unknown>> }
    }
    r.renderAtIndex(0)
    r.renderAtIndex(1)
    r.renderAtIndex(2)
    r.renderAtIndex(3)
    await Promise.all(Array.from(r.state.pendingRenders.values()))

    expect(behavior.rangeRequests.length).toBe(1)
    expect(behavior.fullGetCount).toBe(0)
    renderer.dispose()
  })

  test('falls back seamlessly to full .sub download when server does not support Range (200 OK)', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior({ supportRange: false })
    lastDrawnPixels = null

    let loadError: Error | null = null
    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true,
      onError: (err) => {
        loadError = err
      }
    })

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )

    expect(loadError).toBeNull()
    expect(behavior.rangeRequests.length).toBe(0)
    expect(behavior.fullGetCount).toBeGreaterThanOrEqual(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    renderer.dispose()
  })

  test('falls back cleanly to full .sub download if server ignores Range or changes ETag mid-session', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior({ changeEtagAfterProbe: true })
    lastDrawnPixels = null

    const warnings: SubtitleDiagnosticWarning[] = []
    let loadError: Error | null = null
    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true,
      onWarning: (w) => warnings.push(w),
      onError: (e) => {
        loadError = e
      }
    })

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )

    expect(loadError).toBeNull()
    expect(warnings.some((w) => w.code === 'RANGE_FALLBACK')).toBe(true)
    expect(behavior.fullGetCount).toBe(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    renderer.dispose()
  })

  test('transient retry recovers cleanly from a dropped/503 range fetch without full download', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior({ failNextRanges: 1 })
    lastDrawnPixels = null

    let loadError: Error | null = null
    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true,
      onError: (e) => {
        loadError = e
      }
    })

    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )

    expect(loadError).toBeNull()
    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(2) // 1 failed 503 + 1 successful retry
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    renderer.dispose()
  })

  test('dispose() mid-fetch aborts cleanly with zero errors or fallback downloads', async () => {
    globalThis.Worker = undefined as unknown as typeof Worker
    workerModule.resetWorkerForTests()
    resetBehavior({ delayRangeMs: 250 })

    let loadError: Error | null = null
    const warnings: SubtitleDiagnosticWarning[] = []
    const cue0Sec = refTimestamps[0] / 1000 + 0.05
    const video = createVideo(cue0Sec)
    const renderer = new renderers.VobSubRenderer({
      video,
      idxUrl: `${baseUrl}/test.idx`,
      subUrl: `${baseUrl}/test.sub`,
      backend: 'canvas2d',
      offscreenRender: false,
      debug: true,
      onError: (e) => {
        loadError = e
      },
      onWarning: (w) => warnings.push(w)
    })

    await waitForCondition(() => behavior.rangeRequests.length >= 1)
    renderer.dispose()
    await Bun.sleep(60)

    expect(loadError).toBeNull()
    expect(warnings.some((w) => w.code === 'RANGE_FALLBACK')).toBe(false)
    expect(behavior.fullGetCount).toBe(0)
  })
})
