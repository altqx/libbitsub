import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { PgsRenderer } from './renderers'
import { createMockContext2D, createMockVideo, installRendererDomHarness, saveGlobals } from './test-harness'
import * as webgpu from './webgpu-renderer'
import * as webgl2 from './webgl2-renderer'
import * as worker from './worker'
import { initWasm } from './wasm'
import type {
  SubtitleData,
  SubtitleRendererBackend,
  SubtitleRendererEvent,
  WorkerRendererState
} from './types'

let restoreDom: (() => void) | undefined
const draws: number[] = []
let canvasDraws = 0
const context = createMockContext2D({
  onDrawImage: () => {
    canvasDraws++
  }
})
const data = (index: number): SubtitleData =>
  ({
    width: 2,
    height: 2,
    compositionData: [
      { x: index, y: 0, pixelData: { width: 1, height: 1, data: new Uint8ClampedArray([255, 255, 255, 255]) } }
    ]
  }) as SubtitleData

let subtitleGate: Promise<void> | null = null

interface PrivateRendererAccess {
  initPromise: Promise<void> | null
  renderSynchronizedFrame(tick: { mediaTime: number; presentedFrames: number | null }): void
  initWebGPU(allowBackendFallback?: boolean): Promise<void>
  initWebGL2(allowBackendFallback?: boolean): Promise<void>
  preferWorkerOffscreenOrCanvas2D(): void
  initCanvas2D(): void
}

const privateAccess = (renderer: PgsRenderer): PrivateRendererAccess =>
  renderer as unknown as PrivateRendererAccess

class StartupRenderer extends PgsRenderer {
  renderFrameOverride: (() => never) | null = null

  get canvasElement(): HTMLCanvasElement | null {
    return this.canvas
  }
  get backend(): SubtitleRendererBackend | null {
    return this.currentRendererBackend
  }
  setPendingWorkerOffscreen(value: boolean): void {
    this.pendingWorkerOffscreen = value
  }
  setOnEvent(handler: (event: SubtitleRendererEvent) => void): void {
    this.onEvent = handler
  }
  public override ensureWorkerOffscreenAttached(): Promise<void> {
    return super.ensureWorkerOffscreenAttached()
  }
  public override updateCanvasSize(): void {
    super.updateCanvasSize()
  }
  public override getPresentationToken(): number {
    return super.getPresentationToken()
  }
  public override getWorkerRendererState(): WorkerRendererState {
    return super.getWorkerRendererState()
  }
  protected override renderFrame(time: number, index: number) {
    if (this.renderFrameOverride) return this.renderFrameOverride()
    return super.renderFrame(time, index)
  }
  protected async init(): Promise<void> {
    await Promise.resolve()
    this.createCanvas()
    if (subtitleGate) await subtitleGate
    this.isLoaded = true
    this.startRenderLoop()
  }
  protected findCurrentIndex(time: number): number {
    return time < 2 ? Math.floor(time) : -1
  }
  protected getRenderOutcome(
    index: number
  ): { status: 'ready'; data: SubtitleData } | { status: 'empty' } | { status: 'pending' } {
    return { status: 'ready', data: data(index) }
  }
  tick(): void {
    privateAccess(this).renderSynchronizedFrame({ mediaTime: this.video.currentTime, presentedFrames: null })
  }
}
function deferred() {
  let resolve!: () => void
  let reject!: (reason: Error) => void
  const promise = new Promise<void>((yes, no) => {
    resolve = yes
    reject = no
  })
  return { promise, resolve, reject }
}
async function settle() {
  await new Promise<void>((resolve) => setTimeout(resolve, 0))
}
const video = (paused = true): HTMLVideoElement => createMockVideo({ width: 2, height: 2, paused, withParent: false })
const active: PgsRenderer[] = []
function create(backend: 'webgpu' | 'webgl2' | 'canvas2d', paused = true) {
  const v = video(paused)
  const renderer = new StartupRenderer({ video: v, backend, offscreenRender: false })
  active.push(renderer)
  return { renderer, video: v }
}
beforeAll(() => {
  restoreDom = installRendererDomHarness({
    context2d: context,
    webgl2Context: {},
    canvasWidth: 2,
    canvasHeight: 2,
    imageData: false
  }).restore
})
afterEach(() => {
  active.splice(0).forEach((r) => r.dispose())
  mocks.splice(0).forEach((m) => m.mockRestore())
  draws.length = 0
  canvasDraws = 0
  subtitleGate = null
})
const mocks: Array<{ mockRestore(): void }> = []
beforeEach(() => {
  webgl2.resetWebGL2SupportCacheForTests()
})
function backendMocks(kind: 'webgpu' | 'webgl2', gate: ReturnType<typeof deferred>, stage = 'init') {
  const proto = kind === 'webgpu' ? webgpu.WebGPURenderer.prototype : webgl2.WebGL2Renderer.prototype
  const live = new Set<object>()
  function allocate(this: object): Promise<void> {
    return gate.promise.then(
      () => {
        live.add(this)
      },
      (error) => {
        live.add(this)
        throw error
      }
    )
  }
  mocks.push(
    spyOn(proto, 'init').mockImplementation(function () {
      return stage === 'init' ? allocate.call(this) : Promise.resolve()
    })
  )
  const canvas = spyOn(proto, 'setCanvas').mockImplementation(function () {
    return stage === 'setCanvas' ? allocate.call(this) : Promise.resolve()
  })
  mocks.push(
    canvas,
    spyOn(proto, 'render').mockImplementation((compositions) => {
      draws.push(compositions[0].x)
    })
  )
  const clear = spyOn(proto, 'clear').mockImplementation(() => {})
  const destroy = spyOn(proto, 'destroy').mockImplementation(function () {
    live.delete(this)
  })
  mocks.push(clear, destroy)
  return { canvas, destroy, clear, live }
}
afterAll(() => {
  restoreDom?.()
  webgl2.resetWebGL2SupportCacheForTests()
})
describe('graphics backend startup', () => {
  for (const kind of ['webgpu', 'webgl2'] as const)
    test(`${kind} constructor failure falls back and redraws the paused cue`, async () => {
      const { renderer } = create('canvas2d')
      await settle()
      canvasDraws = 0
      const gate = deferred()
      gate.resolve()
      if (kind === 'webgpu') backendMocks('webgl2', gate)
      const ctorSpy = kind === 'webgpu' ? spyOn(webgpu, 'WebGPURenderer') : spyOn(webgl2, 'WebGL2Renderer')
      mocks.push(
        ctorSpy.mockImplementation(function () {
          throw new Error('constructor failed')
        })
      )
      await (kind === 'webgpu' ? privateAccess(renderer).initWebGPU() : privateAccess(renderer).initWebGL2())
      await settle()
      expect(renderer.backend).toBe(kind === 'webgpu' ? 'webgl2' : 'canvas2d')
      expect(kind === 'webgpu' ? draws : [canvasDraws]).toEqual(kind === 'webgpu' ? [0] : [1])
    })

  for (const [paused, time] of [
    [true, 0],
    [true, 1],
    [true, 2],
    [false, 0]
  ] as const)
    test(`worker attachment reconciles ${paused ? 'paused' : 'playing'} presentation at ${time}`, async () => {
      const { renderer, video: v } = create('canvas2d', paused)
      await settle()
      if (!paused) renderer.tick()
      expect(renderer.getStats().currentIndex).toBe(0)
      const token = renderer.getPresentationToken()
      const state = renderer.getWorkerRendererState()
      Object.assign(state, { useWorker: true, workerReady: true, sessionId: 'startup' })
      renderer.setPendingWorkerOffscreen(true)
      renderer.canvasElement!.transferControlToOffscreen = () => ({}) as OffscreenCanvas
      const attach = deferred()
      const resize = deferred()
      const presented: number[] = []
      mocks.push(
        spyOn(worker, 'sendToWorker').mockImplementation(async (request) => {
          if (request.type === 'attachOffscreenCanvas') {
            await attach.promise
            return { type: 'offscreenAttached', sessionId: 'startup' }
          }
          if (request.type === 'resizeOffscreenCanvas') await resize.promise
          if (request.type === 'presentOffscreen') {
            presented.push(request.index)
            return {
              type: 'offscreenPresented',
              sessionId: 'startup',
              status: request.index < 0 ? 'cleared' : 'rendered',
              width: 2,
              height: 2,
              compositionCount: request.index < 0 ? 0 : 1
            }
          }
          return { type: 'offscreenDetached', sessionId: 'startup' }
        })
      )
      const ready = renderer.ensureWorkerOffscreenAttached()
      v.currentTime = time
      attach.resolve()
      await settle()
      expect(presented).toEqual([])
      resize.resolve()
      await ready
      expect(renderer.getPresentationToken()).toBeGreaterThan(token)
      if (!paused) {
        expect(presented).toEqual([])
        renderer.tick()
      }
      await settle()
      expect(presented).toEqual([time < 2 ? time : -1])
    })

  test('automatic WebGPU failure starts WebGL2 and redraws only when it becomes ready', async () => {
    const gpu = deferred()
    const gl = deferred()
    backendMocks('webgpu', gpu)
    backendMocks('webgl2', gl)
    const { renderer } = create('canvas2d')
    await settle()
    const startup = privateAccess(renderer).initWebGPU()
    gpu.reject(new Error('no GPU'))
    await startup
    expect(draws).toEqual([])
    gl.resolve()
    await settle()
    expect(draws).toEqual([0])
    expect(renderer.backend).toBe('webgl2')
  })

  for (const kind of ['webgpu', 'webgl2'] as const) {
    for (const failure of ['draw', 'event'])
      test(`${kind} preserves healthy resources when ${failure} throws`, async () => {
        const gate = deferred()
        gate.resolve()
        const { destroy, live } = backendMocks(kind, gate)
        const { renderer } = create('canvas2d')
        await settle()
        const error = new Error('consumer presentation error')
        if (failure === 'draw')
          renderer.renderFrameOverride = () => {
            throw error
          }
        else
          renderer.setOnEvent(() => {
            throw error
          })
        const internals = privateAccess(renderer)
        const fallback = spyOn(internals, kind === 'webgpu' ? 'preferWorkerOffscreenOrCanvas2D' : 'initCanvas2D')
        mocks.push(fallback)
        await expect(kind === 'webgpu' ? internals.initWebGPU() : internals.initWebGL2()).rejects.toThrow(error)
        expect(destroy).not.toHaveBeenCalled()
        expect(fallback).not.toHaveBeenCalled()
        expect(live.size).toBe(1)
      })

    test(`${kind} readiness replaces the pending decode presentation observer`, async () => {
      const gate = deferred()
      backendMocks(kind, gate)
      const decode = deferred()
      let decoded = false
      const pending = decode.promise.then(() => {
        decoded = true
        return data(0)
      })
      class PendingRenderer extends StartupRenderer {
        protected getRenderOutcome(
          index: number
        ): { status: 'ready'; data: SubtitleData } | { status: 'empty' } | { status: 'pending' } {
          if (decoded) return { status: 'ready', data: data(index) }
          this.watchPendingRender(index, pending)
          return { status: 'pending' }
        }
      }
      const renderer = new PendingRenderer({ video: video(), backend: kind, offscreenRender: false })
      active.push(renderer)
      await privateAccess(renderer).initPromise
      const token = renderer.getPresentationToken()
      gate.resolve()
      await settle()
      expect(renderer.getPresentationToken()).toBeGreaterThan(token)
      expect(draws).toEqual([])
      decode.resolve()
      await pending
      await settle()
      expect(draws).toEqual([0])
    })
  }

  for (const stage of ['before-canvas', 'before-loading', 'loading', 'offscreen'])
    test(`real base init stops after disposal during ${stage}`, async () => {
      await initWasm()
      const entered = deferred()
      const released = deferred()
      class LifecycleRenderer extends PgsRenderer {
        get canvasElement(): HTMLCanvasElement | null {
          return this.canvas
        }
        get scheduler() {
          return this.frameScheduler
        }
        get observer(): ResizeObserver | null {
          return this.resizeObserver
        }
        protected createCanvas(): void {
          super.createCanvas()
          if (stage === 'before-loading') entered.resolve()
        }
        protected async loadSubtitles(): Promise<void> {
          if (stage === 'loading') {
            entered.resolve()
            await released.promise
          }
          this.isLoaded = true
        }
        protected async ensureWorkerOffscreenAttached(): Promise<void> {
          if (stage === 'offscreen') {
            entered.resolve()
            await released.promise
          }
        }
      }
      const renderer = new LifecycleRenderer({ video: video(), backend: 'canvas2d' })
      active.push(renderer)
      if (stage !== 'before-canvas') await entered.promise
      renderer.dispose()
      released.resolve()
      await privateAccess(renderer).initPromise
      expect(renderer.canvasElement).toBeNull()
      expect(renderer.scheduler).toBeNull()
      expect(renderer.observer).toBeNull()
    })

  for (const kind of ['webgpu', 'webgl2'] as const) {
    test(`${kind} redraws the paused cue decoded before readiness`, async () => {
      const gate = deferred()
      backendMocks(kind, gate)
      const { renderer } = create(kind)
      await settle()
      expect(renderer.getStats().currentIndex).toBe(0)
      expect(draws).toEqual([])
      gate.resolve()
      await settle()
      expect(draws).toEqual([0])
    })
    test(`${kind} playing startup draws on the next synchronized frame`, async () => {
      const gate = deferred()
      backendMocks(kind, gate)
      const { renderer } = create(kind, false)
      await settle()
      renderer.tick()
      gate.resolve()
      await settle()
      renderer.tick()
      expect(draws).toEqual([0])
    })
    for (const time of [1, 2])
      test(`${kind} reselects at current time ${time}`, async () => {
        const gate = deferred()
        const { clear } = backendMocks(kind, gate)
        const { video: v } = create(kind)
        await settle()
        v.currentTime = time
        gate.resolve()
        await settle()
        expect(draws).toEqual(time === 1 ? [1] : [])
        if (time === 2) expect(clear).toHaveBeenCalledTimes(1)
      })
    test(`${kind} failure falls back and draws the paused cue`, async () => {
      const gate = deferred()
      backendMocks(kind, gate)
      create(kind)
      await settle()
      gate.reject(new Error('unavailable'))
      await settle()
      expect(canvasDraws).toBe(1)
    })
    for (const stage of ['init', 'setCanvas'])
      for (const fails of [false, true]) {
        test(`${kind} disposal during ${stage} ${fails ? 'failure' : 'success'} releases late work`, async () => {
          const gate = deferred()
          const { destroy, canvas, live } = backendMocks(kind, gate, stage)
          const { renderer } = create(kind)
          await settle()
          renderer.dispose()
          const destroyed = destroy.mock.calls.length
          if (fails) gate.reject(new Error('unavailable'))
          else gate.resolve()
          await settle()
          expect(destroy.mock.calls.length).toBeGreaterThan(destroyed)
          expect(live.size).toBe(0)
          expect(draws).toEqual([])
          expect(canvasDraws).toBe(0)
          if (stage === 'init') expect(canvas).not.toHaveBeenCalled()
          expect(renderer.canvasElement).toBeNull()
        })
      }
    test(`${kind} early readiness renders after subtitle initialization`, async () => {
      const gate = deferred()
      gate.resolve()
      backendMocks(kind, gate)
      const loading = deferred()
      subtitleGate = loading.promise
      const { renderer } = create(kind)
      await settle()
      expect(draws).toEqual([])
      expect(renderer.backend).toBe(kind)
      subtitleGate = null
      loading.resolve()
      await settle()
      expect(draws).toEqual([0])
    })
  }
})

test('falls back to window resize events without ResizeObserver', async () => {
  const listeners = new Map<string, () => void>()
  const win = globalThis.window as unknown as Record<string, unknown>
  const restoreResizeObserver = saveGlobals(['ResizeObserver'])
  win.addEventListener = (type: string, listener: () => void) => listeners.set(type, listener)
  win.removeEventListener = (type: string, listener: () => void) => {
    if (listeners.get(type) === listener) listeners.delete(type)
  }
  Reflect.deleteProperty(globalThis, 'ResizeObserver')
  try {
    const { renderer } = create('canvas2d')
    await settle()
    expect(renderer.canvasElement).not.toBeNull()
    expect(listeners.has('resize')).toBe(true)

    const updateCanvasSize = spyOn(renderer, 'updateCanvasSize')
    listeners.get('resize')!()
    expect(updateCanvasSize).toHaveBeenCalledTimes(1)
    updateCanvasSize.mockRestore()

    renderer.dispose()
    expect(listeners.has('resize')).toBe(false)
  } finally {
    restoreResizeObserver()
    delete win.addEventListener
    delete win.removeEventListener
  }
})
