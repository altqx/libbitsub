import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { initWasm } from './wasm'
import { PgsParser, DvbParser, VobSubParserLowLevel, UnifiedSubtitleParser } from './parsers'
import type { WorkerRequest } from './types'

type RendererModule = typeof import('./renderers')
type WorkerModule = typeof import('./worker')

const originalWorker = globalThis.Worker
const originalWindow = globalThis.window
const originalDocument = globalThis.document
const originalResizeObserver = globalThis.ResizeObserver
const originalRequestAnimationFrame = globalThis.requestAnimationFrame
const originalCancelAnimationFrame = globalThis.cancelAnimationFrame
const originalImageData = globalThis.ImageData

// 60 cues, 1 second each
const CUE_COUNT = 60
const STARTS = Float64Array.from({ length: CUE_COUNT }, (_, i) => i * 1000)

let renderers: RendererModule
let workerModule: WorkerModule

const context2d = {
  clearRect() {},
  save() {},
  restore() {},
  putImageData() {},
  drawImage() {},
  globalAlpha: 1
}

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

  static releaseOne(): void {
    const fn = CoalescingFakeWorker.held.shift()
    fn?.()
  }

  static releaseAll(): void {
    for (const fn of CoalescingFakeWorker.held.splice(0)) fn()
  }
}

interface TestVideo extends HTMLVideoElement {
  fire(type: string): void
}

function createVideo(): TestVideo {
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
  const listeners = new Map<string, Set<() => void>>()
  return {
    currentTime: 0,
    paused: true,
    ended: false,
    videoWidth: 1920,
    videoHeight: 1080,
    parentElement: parent,
    addEventListener(type: string, listener: () => void) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(listener)
    },
    removeEventListener(type: string, listener: () => void) {
      listeners.get(type)?.delete(listener)
    },
    getBoundingClientRect: () => ({ x: 0, y: 0, width: 1920, height: 1080 }),
    fire(type: string) {
      for (const listener of listeners.get(type) ?? []) listener()
    }
  } as unknown as TestVideo
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 10))

beforeAll(async () => {
  await initWasm()
  Object.assign(globalThis, {
    Worker: CoalescingFakeWorker,
    window: {
      devicePixelRatio: 1,
      getComputedStyle: () => ({ position: 'static' })
    },
    document: {
      createElement: () => ({
        width: 1920,
        height: 1080,
        style: {},
        parentElement: null,
        parentNode: null,
        getContext: (kind: string) => (kind === '2d' ? context2d : null),
        transferControlToOffscreen: () => ({})
      })
    },
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    requestAnimationFrame: () => 1,
    cancelAnimationFrame: () => {},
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
})

afterAll(() => {
  workerModule.resetWorkerForTests()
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

describe('WASM handle .free() cleanup and parser metadata bounds', () => {
  test('calls .free() on WASM frame, composition, and unified result handles (including mock-safe fallback)', () => {
    let pgsFrameFreed = 0
    let pgsCompFreed = 0
    const pgsParser = new PgsParser()
    ;(pgsParser as any).convertFrame({
      width: 10,
      height: 10,
      compositionCount: 2,
      getComposition: () => ({
        width: 1,
        height: 1,
        x: 0,
        y: 0,
        getRgba: () => new Uint8Array([255, 255, 255, 255]),
        free: () => {
          pgsCompFreed++
        }
      }),
      free: () => {
        pgsFrameFreed++
      }
    })
    expect(pgsFrameFreed).toBe(1)
    expect(pgsCompFreed).toBe(2)

    // Mock without .free() must not throw
    expect(() =>
      (pgsParser as any).convertFrame({
        width: 10,
        height: 10,
        compositionCount: 1,
        getComposition: () => ({
          width: 1,
          height: 1,
          x: 0,
          y: 0,
          getRgba: () => new Uint8Array([255, 255, 255, 255])
        })
      })
    ).not.toThrow()
    pgsParser.dispose()

    let dvbFrameFreed = 0
    let dvbCompFreed = 0
    const dvbParser = new DvbParser()
    ;(dvbParser as any).convertFrame({
      width: 10,
      height: 10,
      compositionCount: 1,
      getComposition: () => ({
        width: 1,
        height: 1,
        x: 0,
        y: 0,
        getRgba: () => new Uint8Array([255, 255, 255, 255]),
        free: () => {
          dvbCompFreed++
        }
      }),
      free: () => {
        dvbFrameFreed++
      }
    })
    expect(dvbFrameFreed).toBe(1)
    expect(dvbCompFreed).toBe(1)
    dvbParser.dispose()

    let vobFrameFreed = 0
    const vobParser = new VobSubParserLowLevel()
    ;(vobParser as any).convertFrame({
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
    ;(unified as any).convertResult({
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
    let renderCalls = 0
    const origRender = parser.renderAtIndex.bind(parser)
    ;(parser as any).parser = {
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
    expect((parser as any).cueMetadataCache.size).toBe(256)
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
    await (renderer as any).initPromise
    await settle()

    // subContent is released after load
    expect((renderer as any).subContent).toBeUndefined()

    CoalescingFakeWorker.requests = []
    CoalescingFakeWorker.holdRenders = true

    // Rapidly scrub through 25 distinct cues (1..25)
    for (let i = 1; i <= 25; i++) {
      video.currentTime = i + 0.2
      video.fire('seeked')
    }

    // Only the first in-flight seek (1) was posted; intermediate seeks 2..24 were coalesced into 25
    const postedBeforeRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex')
    expect(postedBeforeRelease.map((r) => r.index)).toEqual([1])

    // Release the stale in-flight render (1); it must NOT pollute frameCache and must dispatch final target (25)
    CoalescingFakeWorker.holdRenders = false
    CoalescingFakeWorker.releaseAll()
    await settle()

    const postedAfterRelease = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex')
    expect(postedAfterRelease.map((r) => r.index)).toEqual([1, 25])
    expect((renderer as any).state.frameCache.has(1)).toBe(false)
    expect((renderer as any).state.frameCache.has(25)).toBe(true)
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
    await (renderer as any).initPromise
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

    // Verify offscreenFrameMetadata stays bounded at 256
    for (let i = 0; i < 400; i++) {
      ;(renderer as any).setOffscreenFrameMetadata(i, {
        width: 1920,
        height: 1080,
        bounds: null,
        compositionCount: 1
      })
    }
    expect((renderer as any).offscreenFrameMetadata.size).toBe(256)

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
    await (renderer as any).initPromise
    await settle()

    // Warm cues 5, 6, 7
    for (const idx of [5, 6, 7]) {
      video.currentTime = idx + 0.2
      video.fire('seeked')
      await settle()
    }

    CoalescingFakeWorker.requests = []

    // Micro-seek back and forth between 5, 6, 7 — must hit cache 100% with 0 worker renders & 0 clearPgsCache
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

    // Prefetch around index 20 (before: 2, after: 3) -> must request forward [21, 22, 23] before backward [18, 19]
    CoalescingFakeWorker.requests = []
    await renderer.prefetchAroundTime(20.2, 2, 3)
    const prefetched = CoalescingFakeWorker.requests.filter((r) => r.type === 'renderPgsAtIndex').map((r) => r.index)
    expect(prefetched).toEqual([21, 22, 23, 18, 19])

    // Explicit clearFrameCache still clears both main-thread and worker caches
    CoalescingFakeWorker.requests = []
    renderer.clearFrameCache()
    expect(CoalescingFakeWorker.requests.filter((r) => r.type === 'clearPgsCache')).toHaveLength(1)

    renderer.dispose()
  })

  test('computes accurate stats with O(1) ring buffer and head-index FPS window', async () => {
    const video = createVideo()
    const renderer = new renderers.PgsRenderer({
      video,
      subContent: new ArrayBuffer(16),
      backend: 'canvas2d',
      offscreenRender: false
    })
    await (renderer as any).initPromise

    const r = renderer as any
    const baseNow = performance.now()
    for (let i = 1; i <= 100; i++) {
      r.recordRenderPerformance(i, baseNow, false)
    }

    const stats = renderer.getStats()
    // Ring buffer holds last 60 samples: 41..100 -> min=41, max=100, avg=70.5
    expect(stats.minRenderTime).toBe(41)
    expect(stats.maxRenderTime).toBe(100)
    expect(stats.avgRenderTime).toBe(70.5)
    expect(stats.lastRenderTime).toBe(100)
    expect(stats.renderFps).toBeGreaterThanOrEqual(100)

    renderer.dispose()
  })
})
