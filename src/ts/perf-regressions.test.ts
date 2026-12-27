import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { initWasm } from './wasm'
import { PgsParser, DvbParser, VobSubParserLowLevel, UnifiedSubtitleParser } from './parsers'
import { createMockVideo, installRendererDomHarness } from './test-harness'
import type { WorkerRendererState, WorkerRequest } from './types'

type RendererModule = typeof import('./renderers')
type WorkerModule = typeof import('./worker')

let restoreDom: (() => void) | undefined

const CUE_COUNT = 60
const STARTS = Float64Array.from({ length: CUE_COUNT }, (_, i) => i * 1000)

let renderers: RendererModule
let workerModule: WorkerModule | undefined

class CoalescingFakeWorker {
  static requests: Array<WorkerRequest & { _id: number }> = []
  static holdRenders = false
  static held: Array<() => void> = []

  onmessage: ((event: MessageEvent) => void) | null = null
  onerror: ((event: ErrorEvent) => void) | null = null

  constructor(..._args: unknown[]) {}

  postMessage(message: WorkerRequest & { _id: number }): void {
    CoalescingFakeWorker.requests.push(message)
    const reply = (response: object) => this.onmessage?.({ data: { _id: message._id, ...response } } as MessageEvent)
    const metadata = { format: 'pgs', cueCount: STARTS.length, screenWidth: 1920, screenHeight: 1080 }

    switch (message.type) {
      case 'init':
        queueMicrotask(() => reply({ type: 'initComplete', success: true }))
        break
      case 'loadPgs':
        queueMicrotask(() =>
          reply({
            type: 'pgsLoaded',
            count: STARTS.length,
            byteLength: 8,
            metadata,
            timestamps: new Float64Array(STARTS)
          })
        )
        break
      case 'attachOffscreenCanvas':
        queueMicrotask(() => reply({ type: 'offscreenAttached' }))
        break
      case 'resizeOffscreenCanvas':
        queueMicrotask(() => reply({ type: 'offscreenResized' }))
        break
      case 'renderPgsAtIndex': {
        const respond = () =>
          reply({
            type: 'pgsFrame',
            frame: {
              width: 1920,
              height: 1080,
              compositions: [
                { x: message.index, y: 10, width: 1, height: 1, rgba: new Uint8Array([255, 255, 255, 255]) }
              ]
            }
          })
        if (CoalescingFakeWorker.holdRenders) CoalescingFakeWorker.held.push(respond)
        else queueMicrotask(respond)
        break
      }
      case 'presentOffscreen': {
        const respond = () =>
          reply({
            type: 'offscreenPresented',
            status: message.index < 0 ? 'cleared' : 'rendered',
            width: 1920,
            height: 1080,
            compositionCount: message.index < 0 ? 0 : 1,
            bounds: message.index < 0 ? null : { x: message.index, y: 10, width: 10, height: 10 }
          })
        if (CoalescingFakeWorker.holdRenders) CoalescingFakeWorker.held.push(respond)
        else queueMicrotask(respond)
        break
      }
      case 'setSessionEpoch':
        queueMicrotask(() => reply({ type: 'epochSet' }))
        break
      default:
        queueMicrotask(() => reply({ type: 'cleared' }))
    }
  }

  terminate(): void {}

  static releaseAll(): void {
    for (const fn of CoalescingFakeWorker.held.splice(0)) fn()
  }
}

interface PgsRendererInternals {
  initPromise: Promise<void>
  subContent: ArrayBuffer | undefined
  state: WorkerRendererState
  setOffscreenFrameMetadata(
    index: number,
    meta: { width: number; height: number; bounds: null; compositionCount: number }
  ): void
  offscreenFrameMetadata: Map<number, unknown>
  recordRenderPerformance(renderTime: number, capturedAt: number, countAsDropped?: boolean): void
  perfStats: {
    fpsTimestamps: number[]
    fpsHead: number
  }
}

const rendererInternals = (renderer: InstanceType<RendererModule['PgsRenderer']>): PgsRendererInternals =>
  renderer as unknown as PgsRendererInternals

const createVideo = () => createMockVideo()

const settle = () => new Promise((resolve) => setTimeout(resolve, 10))

beforeAll(async () => {
  await initWasm()
  restoreDom = installRendererDomHarness({
    worker: CoalescingFakeWorker,
    canvasWidth: 1920,
    canvasHeight: 1080,
    transferControlToOffscreen: true
  }).restore

  workerModule = await import('./worker')
  workerModule.resetWorkerForTests()
  renderers = await import('./renderers')
})

afterAll(() => {
  workerModule?.resetWorkerForTests()
  restoreDom?.()
})

describe('WASM handle .free() cleanup and parser metadata bounds', () => {
  test('calls .free() on WASM frame and unified result handles (including mock-safe fallback)', () => {
    let pgsFrameFreed = 0
    const pgsParser = new PgsParser()
    const pgsInternal = pgsParser as unknown as { convertFrame(frame: object): unknown }
    pgsInternal.convertFrame({
      width: 10,
      height: 10,
      getCompositionCount: () => 2,
      getCompositionWidth: () => 1,
      getCompositionHeight: () => 1,
      getCompositionX: () => 0,
      getCompositionY: () => 0,
      getCompositionRgba: () => new Uint8Array([255, 255, 255, 255]),
      free: () => {
        pgsFrameFreed++
      }
    })
    expect(pgsFrameFreed).toBe(1)

    expect(() =>
      pgsInternal.convertFrame({
        width: 10,
        height: 10,
        getCompositionCount: () => 1,
        getCompositionWidth: () => 1,
        getCompositionHeight: () => 1,
        getCompositionX: () => 0,
        getCompositionY: () => 0,
        getCompositionRgba: () => new Uint8Array([255, 255, 255, 255])
      })
    ).not.toThrow()
    pgsParser.dispose()

    let dvbFrameFreed = 0
    const dvbParser = new DvbParser()
    ;(dvbParser as unknown as { convertFrame(frame: object): unknown }).convertFrame({
      width: 10,
      height: 10,
      getCompositionCount: () => 1,
      getCompositionWidth: () => 1,
      getCompositionHeight: () => 1,
      getCompositionX: () => 0,
      getCompositionY: () => 0,
      getCompositionRgba: () => new Uint8Array([255, 255, 255, 255]),
      free: () => {
        dvbFrameFreed++
      }
    })
    expect(dvbFrameFreed).toBe(1)
    dvbParser.dispose()

    let vobFrameFreed = 0
    const vobParser = new VobSubParserLowLevel()
    ;(vobParser as unknown as { convertFrame(frame: object): unknown }).convertFrame({
      screenWidth: 720,
      screenHeight: 480,
      width: 1,
      height: 1,
      x: 0,
      y: 0,
      getRgba: () => new Uint8Array([255, 255, 255, 255]),
      free: () => {
        vobFrameFreed++
      }
    })
    expect(vobFrameFreed).toBe(1)
    vobParser.dispose()

    let unifiedResultFreed = 0
    const unified = new UnifiedSubtitleParser()
    ;(unified as unknown as { convertResult(result: object): unknown }).convertResult({
      screenWidth: 1920,
      screenHeight: 1080,
      compositionCount: 1,
      getCompositionRgba: () => new Uint8Array([255, 255, 255, 255]),
      getCompositionWidth: () => 1,
      getCompositionHeight: () => 1,
      getCompositionX: () => 0,
      getCompositionY: () => 0,
      free: () => {
        unifiedResultFreed++
      }
    })
    expect(unifiedResultFreed).toBe(1)
    unified.dispose()
  })

  test('caps parser cueMetadataCache at 256 entries and avoids double-decode when renderedFrame is passed', () => {
    const parser = new PgsParser()
    const parserInternal = parser as unknown as {
      parser: {
        count: number
        screenWidth: number
        screenHeight: number
        getCueStartTime(i: number): number
        getCueEndTime(i: number): number
        getCueCompositionCount(): number
        getCuePaletteId(): number
        getCueCompositionState(): number
        free(): void
      }
      cueMetadataCache: Map<number, unknown>
    }
    let renderCalls = 0
    const origRender = parser.renderAtIndex.bind(parser)
    parserInternal.parser = {
      count: 400,
      screenWidth: 1920,
      screenHeight: 1080,
      getCueStartTime: (i: number) => i * 1000,
      getCueEndTime: (i: number) => (i + 1) * 1000,
      getCueCompositionCount: () => 1,
      getCuePaletteId: () => 0,
      getCueCompositionState: () => 0,
      free: () => {}
    }
    parser.renderAtIndex = (index: number) => {
      renderCalls++
      return origRender(index)
    }

    const fakeFrame = {
      width: 1920,
      height: 1080,
      compositionData: [{ x: 1, y: 2, pixelData: new ImageData(new Uint8ClampedArray(4), 1, 1) }]
    }

    for (let i = 0; i < 350; i++) {
      const meta = parser.getCueMetadata(i, fakeFrame)
      expect(meta?.index).toBe(i)
    }
    expect(renderCalls).toBe(0)
    expect(parserInternal.cueMetadataCache.size).toBe(256)
    parser.dispose()
  })
})

describe('Worker seek coalescing, LRU cache retention, prefetch order, and bounded metadata', () => {
  test('coalesces rapid scrub storms to at most 2 worker renders without stale cache pollution', async () => {
    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.held = []

    const video = createVideo()
    const renderer = new renderers.PgsRenderer({
      video,
      subContent: new ArrayBuffer(16),
      backend: 'canvas2d',
      offscreenRender: false
    })
    const internals = rendererInternals(renderer)
    await internals.initPromise
    await settle()

    expect(internals.subContent).toBeUndefined()

    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = true

    for (let i = 1; i <= 25; i++) {
      video.currentTime = i + 0.2
      video.fire('seeked')
    }

    const postedBeforeRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex')
    expect(postedBeforeRelease.map((r) => r.index)).toEqual([1])

    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.releaseAll()
    await settle()

    const postedAfterRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex')
    expect(postedAfterRelease.map((r) => r.index)).toEqual([1, 25])
    expect(internals.state.frameCache.has(1)).toBe(false)
    expect(internals.state.frameCache.has(25)).toBe(true)
    expect(renderer.getCurrentCueMetadata()?.index).toBe(25)

    renderer.dispose()
  })

  test('coalesces rapid worker-offscreen scrubs and caps offscreenFrameMetadata at 256', async () => {
    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.held = []

    const video = createVideo()
    const renderer = new renderers.PgsRenderer({
      video,
      subContent: new ArrayBuffer(16),
      backend: 'worker-offscreen',
      offscreenRender: true
    })
    const internals = rendererInternals(renderer)
    await internals.initPromise
    await settle()

    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = true

    for (let i = 1; i <= 20; i++) {
      video.currentTime = i + 0.2
      video.fire('seeked')
    }

    const postedBeforeRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'presentOffscreen')
    expect(postedBeforeRelease.map((r) => r.index)).toEqual([1])

    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.releaseAll()
    await settle()

    const postedAfterRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'presentOffscreen')
    expect(postedAfterRelease.map((r) => r.index)).toEqual([1, 20])

    for (let i = 0; i < 400; i++) {
      internals.setOffscreenFrameMetadata(i, {
        width: 1920,
        height: 1080,
        bounds: null,
        compositionCount: 1
      })
    }
    expect(internals.offscreenFrameMetadata.size).toBe(256)

    renderer.dispose()
  })

  test('retains LRU frameCache across seeks (zero worker decodes on micro-seeks) and prefetches forward-first', async () => {
    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.held = []

    const video = createVideo()
    const renderer = new renderers.PgsRenderer({
      video,
      subContent: new ArrayBuffer(16),
      backend: 'canvas2d',
      offscreenRender: false
    })
    await rendererInternals(renderer).initPromise
    await settle()

    for (const idx of [5, 6, 7]) {
      video.currentTime = idx + 0.2
      video.fire('seeked')
      await settle()
    }

    CoalescingFakeWorker.requests = []

    for (let round = 0; round < 5; round++) {
      for (const idx of [5, 6, 7]) {
        video.currentTime = idx + 0.2
        video.fire('seeked')
        expect(renderer.getCurrentCueMetadata()?.index).toBe(idx)
      }
    }
    await settle()

    expect(CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex')).toHaveLength(0)
    expect(CoalescingFakeWorker.requests.filter((r) => r.type === 'clearPgsCache')).toHaveLength(0)

    CoalescingFakeWorker.requests = []
    await renderer.prefetchAroundTime(20.2, 2, 3)
    const prefetched = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex').map((r) => r.index)
    expect(prefetched).toEqual([21, 22, 23, 18, 19])

    CoalescingFakeWorker.requests = []
    renderer.clearFrameCache()
    expect(CoalescingFakeWorker.requests.filter((r) => r.type === 'clearPgsCache')).toHaveLength(1)

    renderer.dispose()
  })

  test('computes accurate stats with O(1) ring buffer and head-index FPS window', async () => {
    const video = createVideo()
    video.currentTime = -1
    const renderer = new renderers.PgsRenderer({
      video,
      subContent: new ArrayBuffer(16),
      backend: 'canvas2d',
      offscreenRender: false
    })
    const internals = rendererInternals(renderer)
    await internals.initPromise

    const baseNow = performance.now()
    for (let i = 1; i <= 10; i++) {
      internals.recordRenderPerformance(i, baseNow - 2500, false)
    }
    for (let i = 11; i <= 70; i++) {
      internals.recordRenderPerformance(i, baseNow - 1200, false)
    }
    expect(internals.perfStats.fpsHead).toBe(10)
    expect(internals.perfStats.fpsTimestamps.length).toBe(70)

    for (let i = 71; i <= 100; i++) {
      internals.recordRenderPerformance(i, baseNow, false)
    }
    expect(internals.perfStats.fpsHead).toBe(0)
    expect(internals.perfStats.fpsTimestamps.length).toBe(30)

    const stats = renderer.getStats()
    expect(stats.minRenderTime).toBe(41)
    expect(stats.maxRenderTime).toBe(100)
    expect(stats.avgRenderTime).toBe(70.5)
    expect(stats.lastRenderTime).toBe(100)
    expect(stats.renderFps).toBe(30)

    renderer.dispose()
  })
})
