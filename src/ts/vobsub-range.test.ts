import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

import { createMockContext2D, createMockVideo, installRendererDomHarness, type MockVideoElement } from './test-harness'
import type { SubtitleDiagnosticWarning, WorkerRequest } from './types'
import { initWasm, getWasm } from './wasm'

type RendererModule = typeof import('./renderers')
type WorkerModule = typeof import('./worker')
type ParsersModule = typeof import('./parsers')
type VobSubRenderer = InstanceType<RendererModule['VobSubRenderer']>

let restoreDom: (() => void) | undefined

const fixtureDir = join(import.meta.dir, '../../crates/core/src/testfiles')
const fixtureIdx = readFileSync(join(fixtureDir, 'vobsub.idx'), 'utf8')
const fixtureSub = new Uint8Array(readFileSync(join(fixtureDir, 'vobsub.sub')))
const fixtureIdxBytes = new TextEncoder().encode(fixtureIdx)

let renderers: RendererModule
let workerModule: WorkerModule
let parsersModule: ParsersModule

let lastDrawnPixels: Uint8ClampedArray | null = null
let onDraw: (() => void) | null = null

const mockCtx = createMockContext2D({
  onPutImageData: (img) => {
    lastDrawnPixels = new Uint8ClampedArray(img.data)
  },
  onDrawImage: () => {
    onDraw?.()
  }
})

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

const createVideo = (initialTime: number): MockVideoElement =>
  createMockVideo({ width: 720, height: 480, currentTime: initialTime })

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
  failNextRanges: number
  etag: string
  changeEtagAfterProbe: boolean
  delayRangeMs: number
  rangeRequests: string[]
  abortedRangeSeen: boolean
  fullGetCount: number
  wireBytes: number
}

function defaultBehavior(): TestServerBehavior {
  return {
    supportRange: true,
    failNextRanges: 0,
    etag: '"vobsub-test-v1"',
    changeEtagAfterProbe: false,
    delayRangeMs: 0,
    rangeRequests: [],
    abortedRangeSeen: false,
    fullGetCount: 0,
    wireBytes: 0
  }
}

let server: ReturnType<typeof Bun.serve>
let baseUrl: string
const behavior: TestServerBehavior = defaultBehavior()

function resetBehavior(overrides: Partial<TestServerBehavior> = {}): void {
  Object.assign(behavior, defaultBehavior(), overrides)
}

let refTimestamps: Float64Array
let refCue0EndTime: number
let refCue0Pixels: Uint8ClampedArray
let refLastIdx: number
let refLastEndTime: number
let refLastPixels: Uint8ClampedArray

const activeRenderers: VobSubRenderer[] = []

async function mountVobSubRenderer(
  options: {
    time?: number
    worker?: typeof Worker
    serverBehavior?: Partial<TestServerBehavior>
    onError?: (err: Error) => void
    onWarning?: (warning: SubtitleDiagnosticWarning) => void
    waitForCue0?: boolean
  } = {}
): Promise<{ video: MockVideoElement; renderer: VobSubRenderer }> {
  if (options.worker) {
    globalThis.Worker = options.worker
    workerModule.resetWorkerForTests()
  }
  if (options.serverBehavior) {
    resetBehavior(options.serverBehavior)
  }
  const initialTime = options.time ?? refTimestamps[0] / 1000 + 0.05
  const video = createVideo(initialTime)
  const renderer = new renderers.VobSubRenderer({
    video,
    idxUrl: `${baseUrl}/test.idx`,
    subUrl: `${baseUrl}/test.sub`,
    backend: 'canvas2d',
    offscreenRender: false,
    debug: true,
    onError: options.onError,
    onWarning: options.onWarning
  })
  activeRenderers.push(renderer)
  if (options.waitForCue0 !== false) {
    await waitForCondition(
      () => renderer.getLastRenderInfo()?.status === 'rendered' && renderer.getLastRenderInfo()?.index === 0
    )
  }
  return { video, renderer }
}

beforeAll(async () => {
  await initWasm()

  restoreDom = installRendererDomHarness({
    worker: undefined,
    window: {
      location: { origin: 'http://127.0.0.1' },
      addEventListener() {},
      removeEventListener() {}
    },
    context2d: mockCtx,
    strictCanvasTag: true,
    requestAnimationFrame: (cb) => setTimeout(() => cb(performance.now()), 16) as unknown as number,
    cancelAnimationFrame: (id) => clearTimeout(id)
  }).restore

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
            if (req.signal.aborted) {
              behavior.abortedRangeSeen = true
            } else {
              req.signal.addEventListener('abort', () => {
                behavior.abortedRangeSeen = true
              })
            }
            if (behavior.delayRangeMs > 0) {
              await Bun.sleep(behavior.delayRangeMs)
            }
            if (behavior.failNextRanges > 0) {
              behavior.failNextRanges--
              return new Response('Transient error', { status: 503 })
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

beforeEach(() => {
  globalThis.Worker = undefined as unknown as typeof Worker
  workerModule.resetWorkerForTests()
  RealWasmFakeWorker.requests = []
  resetBehavior()
  lastDrawnPixels = null
})

afterEach(() => {
  for (const renderer of activeRenderers.splice(0)) renderer.dispose()
  workerModule.resetWorkerForTests()
  globalThis.Worker = undefined as unknown as typeof Worker
})

afterAll(() => {
  server?.stop()
  workerModule?.resetWorkerForTests()
  restoreDom?.()
})

describe('VobSub IDX-guided on-demand HTTP Range loading', () => {
  test('main-thread mode loads first cue and seeks to final cue with minimal bytes and bit-exact pixels', async () => {
    const { video, renderer } = await mountVobSubRenderer()

    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(1)
    expect(behavior.wireBytes).toBeLessThan(fixtureSub.byteLength / 3)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    expect(renderer.getCueMetadata(0)?.endTime).toBe(refCue0EndTime)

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
  })

  test('worker mode activates on-demand range loading, deduplicates concurrent cues, and refines cueEnds', async () => {
    const { renderer } = await mountVobSubRenderer({
      worker: RealWasmFakeWorker as unknown as typeof Worker
    })

    await renderer.prefetchRange(0, 5)

    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
    expect(renderer.getCueMetadata(0)?.endTime).toBe(refCue0EndTime)
    expect(RealWasmFakeWorker.requests.some((r) => r.type === 'addVobSubSubRange')).toBe(true)
  })

  test('coalesced window deduplication fires only 1 HTTP Range request for concurrent overlapping cues', async () => {
    const { renderer } = await mountVobSubRenderer({
      time: 0,
      serverBehavior: { delayRangeMs: 25 },
      waitForCue0: false
    })
    await (renderer as unknown as { initPromise: Promise<void> }).initPromise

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
  })

  test('falls back seamlessly to full .sub download when server does not support Range (200 OK)', async () => {
    let loadError: Error | null = null
    await mountVobSubRenderer({
      serverBehavior: { supportRange: false },
      onError: (err) => {
        loadError = err
      }
    })

    expect(loadError).toBeNull()
    expect(behavior.rangeRequests.length).toBe(0)
    expect(behavior.fullGetCount).toBeGreaterThanOrEqual(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
  })

  test('falls back cleanly to full .sub download if server ignores Range or changes ETag mid-session', async () => {
    const warnings: SubtitleDiagnosticWarning[] = []
    let loadError: Error | null = null
    await mountVobSubRenderer({
      serverBehavior: { changeEtagAfterProbe: true },
      onWarning: (w) => warnings.push(w),
      onError: (e) => {
        loadError = e
      }
    })

    expect(loadError).toBeNull()
    expect(warnings.some((w) => w.code === 'RANGE_FALLBACK')).toBe(true)
    expect(behavior.fullGetCount).toBe(1)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
  })

  test('transient retry recovers cleanly from a dropped/503 range fetch without full download', async () => {
    let loadError: Error | null = null
    await mountVobSubRenderer({
      serverBehavior: { failNextRanges: 1 },
      onError: (e) => {
        loadError = e
      }
    })

    expect(loadError).toBeNull()
    expect(behavior.fullGetCount).toBe(0)
    expect(behavior.rangeRequests.length).toBe(2)
    expect(Array.from(lastDrawnPixels!)).toEqual(Array.from(refCue0Pixels))
  })

  test('dispose() mid-fetch aborts cleanly with zero errors or fallback downloads', async () => {
    let loadError: Error | null = null
    const warnings: SubtitleDiagnosticWarning[] = []
    const { renderer } = await mountVobSubRenderer({
      serverBehavior: { delayRangeMs: 250 },
      waitForCue0: false,
      onError: (e) => {
        loadError = e
      },
      onWarning: (w) => warnings.push(w)
    })

    await waitForCondition(() => behavior.rangeRequests.length >= 1)
    renderer.dispose()
    await waitForCondition(() => behavior.abortedRangeSeen, 1000)
    await Bun.sleep(20)

    expect(behavior.abortedRangeSeen).toBe(true)
    expect(lastDrawnPixels).toBeNull()
    expect(renderer.getLastRenderInfo()).toBeNull()
    expect(loadError).toBeNull()
    expect(warnings.some((w) => w.code === 'RANGE_FALLBACK')).toBe(false)
    expect(behavior.fullGetCount).toBe(0)
  })
})
