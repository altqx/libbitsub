import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, test } from 'bun:test'

import type { WorkerRequest } from './types'

type RendererModule = typeof import('./renderers')
type WorkerModule = typeof import('./worker')
type VobSubRenderer = InstanceType<RendererModule['VobSubRenderer']>

const GLOBAL_KEYS = [
  'Worker',
  'window',
  'document',
  'ResizeObserver',
  'requestAnimationFrame',
  'cancelAnimationFrame',
  'ImageData'
] as const

let originalGlobals: Array<readonly [(typeof GLOBAL_KEYS)[number], PropertyDescriptor | undefined]> | undefined

const STARTS = new Float64Array([0, 1200, 2400])
const ENDS = new Float64Array([1000, 2400, 3400])

let renderers: RendererModule
let workerModule: WorkerModule | undefined

const ctxCalls = { clearRect: 0, drawImage: 0 }
const context2d = {
  clearRect() {
    ctxCalls.clearRect++
  },
  save() {},
  restore() {},
  putImageData() {},
  drawImage() {
    ctxCalls.drawImage++
  },
  globalAlpha: 1
}

class FakeWorker {
  static requests: WorkerRequest[] = []
  static holdRenders = false
  static held: Array<() => void> = []

  onmessage: ((event: MessageEvent) => void) | null = null
  onerror: ((event: ErrorEvent) => void) | null = null

  constructor(..._args: unknown[]) {}

  postMessage(message: WorkerRequest & { _id: number }): void {
    FakeWorker.requests.push(message)
    const reply = (response: object) => this.onmessage?.({ data: { _id: message._id, ...response } } as MessageEvent)
    const metadata = {
      format: 'vobsub',
      cueCount: STARTS.length,
      screenWidth: 720,
      screenHeight: 480,
      language: 'en',
      trackId: 'en',
      hasIdxMetadata: true
    }

    switch (message.type) {
      case 'init':
        queueMicrotask(() => reply({ type: 'initComplete', success: true }))
        break
      case 'loadVobSub':
        queueMicrotask(() =>
          reply({ type: 'vobSubLoaded', count: STARTS.length, metadata, timestamps: new Float64Array(STARTS) })
        )
        break
      case 'getVobSubTimestamps':
        queueMicrotask(() =>
          reply({
            type: 'vobSubTimestamps',
            timestamps: new Float64Array(STARTS),
            endTimestamps: new Float64Array(ENDS)
          })
        )
        break
      case 'renderVobSubAtIndex': {
        const respond = () =>
          reply({
            type: 'vobSubFrame',
            frame: {
              width: 720,
              height: 480,
              compositions: [{ x: 10, y: 10, width: 1, height: 1, rgba: new Uint8Array([255, 255, 255, 255]) }]
            }
          })
        if (FakeWorker.holdRenders) FakeWorker.held.push(respond)
        else queueMicrotask(respond)
        break
      }
      default:
        queueMicrotask(() => reply({ type: 'ok' }))
    }
  }

  terminate(): void {}

  static releaseHeld(): void {
    for (const respond of FakeWorker.held.splice(0)) respond()
  }
}

interface FakeVideo extends HTMLVideoElement {
  tick(mediaTime: number): void
  fire(type: string): void
}

function createVideo(): FakeVideo {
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
  let callback: ((now: number, metadata: { mediaTime: number; presentedFrames: number }) => void) | null = null
  let presented = 0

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
    requestVideoFrameCallback(cb: typeof callback) {
      callback = cb
      return 1
    },
    cancelVideoFrameCallback() {
      callback = null
    },
    tick(mediaTime: number) {
      const pending = callback
      callback = null
      pending?.(0, { mediaTime, presentedFrames: ++presented })
    },
    fire(type: string) {
      for (const listener of listeners.get(type) ?? []) listener()
    }
  } as unknown as FakeVideo
}

async function createRenderer(video: FakeVideo): Promise<VobSubRenderer> {
  const renderer = new renderers.VobSubRenderer({
    video,
    idxContent: 'id: en, index: 0',
    subContent: new ArrayBuffer(8),
    backend: 'canvas2d',
    offscreenRender: false
  })
  await (renderer as unknown as { initPromise: Promise<void> }).initPromise
  return renderer
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0))
const indexRequests = () => FakeWorker.requests.filter((request) => request.type === 'findVobSubIndex')

beforeAll(async () => {
  originalGlobals = GLOBAL_KEYS.map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  Object.assign(globalThis, {
    Worker: FakeWorker,
    window: {
      devicePixelRatio: 1,
      getComputedStyle: () => ({ position: 'static' })
    },
    document: {
      createElement: (tag: string) => {
        if (tag !== 'canvas') throw new Error(`Unexpected element: ${tag}`)
        return {
          width: 0,
          height: 0,
          style: {},
          parentElement: null,
          parentNode: null,
          getContext: (kind: string) => (kind === '2d' ? context2d : null)
        }
      }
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

beforeEach(() => {
  ctxCalls.clearRect = 0
  ctxCalls.drawImage = 0
  FakeWorker.requests = []
  FakeWorker.holdRenders = false
  FakeWorker.held = []
})

afterEach(() => {
  FakeWorker.holdRenders = false
  FakeWorker.held = []
})

afterAll(() => {
  workerModule?.resetWorkerForTests()
  if (!originalGlobals) return
  for (const [key, descriptor] of originalGlobals) {
    if (descriptor) {
      Object.defineProperty(globalThis, key, descriptor)
    } else {
      Reflect.deleteProperty(globalThis, key)
    }
  }
})

describe('VobSub synchronous cue lookup', () => {
  test('selects the new cue on the tick that crosses its start, with no async index request', async () => {
    FakeWorker.requests = []
    FakeWorker.holdRenders = false
    const video = createVideo()
    video.paused = false
    const renderer = await createRenderer(video)

    video.tick(1.19)
    expect(renderer.getCurrentCueMetadata()?.index).toBeUndefined()
    video.tick(1.2 + 0.001)
    expect(renderer.getCurrentCueMetadata()?.index).toBe(1)

    await settle()
    expect(indexRequests()).toHaveLength(0)
    renderer.dispose()
  })

  test('clears the canvas when the previous cue ends, including while the next bitmap is pending', async () => {
    FakeWorker.requests = []
    FakeWorker.holdRenders = false
    const video = createVideo()
    video.paused = false
    const renderer = await createRenderer(video)

    video.tick(0.5)
    await settle()
    expect(ctxCalls.drawImage).toBeGreaterThan(0)

    ctxCalls.drawImage = 0
    ctxCalls.clearRect = 0
    video.tick(1.1)
    expect(ctxCalls.clearRect).toBe(1)
    expect(ctxCalls.drawImage).toBe(0)

    video.tick(0.5)
    await settle()
    FakeWorker.holdRenders = true
    ctxCalls.drawImage = 0
    ctxCalls.clearRect = 0
    video.tick(1.25)
    expect(ctxCalls.clearRect).toBe(1)
    expect(ctxCalls.drawImage).toBe(0)

    FakeWorker.holdRenders = false
    FakeWorker.releaseHeld()
    await settle()
    expect(ctxCalls.drawImage).toBe(1)
    renderer.dispose()
  })

  test('paints a pending cue as soon as its bitmap arrives within the cue window, while playing', async () => {
    FakeWorker.holdRenders = true
    FakeWorker.held = []
    const video = createVideo()
    video.paused = false
    const renderer = await createRenderer(video)

    video.tick(1.3)
    ctxCalls.drawImage = 0
    FakeWorker.holdRenders = false
    FakeWorker.releaseHeld()
    await settle()
    expect(ctxCalls.drawImage).toBe(1)
    renderer.dispose()
  })
})

describe('renderAtMediaTime', () => {
  test('paints the cached cue for that time synchronously while the video is playing', async () => {
    FakeWorker.holdRenders = false
    const video = createVideo()
    video.paused = false
    const renderer = await createRenderer(video)

    video.tick(1.3)
    await settle()
    video.tick(0.5)
    await settle()

    ctxCalls.drawImage = 0
    renderer.timeOffset = 1
    expect(ctxCalls.drawImage).toBe(0)
    renderer.renderAtMediaTime(0.3)
    expect(ctxCalls.drawImage).toBe(1)
    expect(renderer.getCurrentCueMetadata()?.index).toBe(1)

    ctxCalls.clearRect = 0
    ctxCalls.drawImage = 0
    renderer.timeOffset = 0.6
    expect(renderer.getStats().currentIndex).toBe(-1)
    renderer.renderAtMediaTime(0.5)
    expect(ctxCalls.clearRect).toBe(1)
    expect(ctxCalls.drawImage).toBe(0)
    expect(renderer.getCurrentCueMetadata()).toBeNull()
    renderer.dispose()
  })

  test('clears a visible VobSub cue when seeking into a gap or changing timeOffset into a gap while paused', async () => {
    FakeWorker.holdRenders = false
    const video = createVideo()
    video.currentTime = 0.5
    const cueChanges: Array<number | null> = []
    const renderer = new renderers.VobSubRenderer({
      video,
      idxContent: 'id: en, index: 0',
      subContent: new ArrayBuffer(8),
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (event) => {
        if (event.type === 'cue-change') cueChanges.push(event.cue?.index ?? null)
      }
    })
    await (renderer as unknown as { initPromise: Promise<void> }).initPromise
    await settle()
    expect(renderer.getCurrentCueMetadata()?.index).toBe(0)

    ctxCalls.clearRect = 0
    ctxCalls.drawImage = 0
    video.currentTime = 1.1
    video.fire('seeked')
    expect(ctxCalls.clearRect).toBe(1)
    expect(ctxCalls.drawImage).toBe(0)
    expect(renderer.getCurrentCueMetadata()).toBeNull()
    expect(renderer.getStats().currentIndex).toBe(-1)
    expect(cueChanges.at(-1)).toBeNull()

    video.currentTime = 0.5
    video.fire('seeked')
    await settle()
    expect(renderer.getCurrentCueMetadata()?.index).toBe(0)

    ctxCalls.clearRect = 0
    ctxCalls.drawImage = 0
    renderer.timeOffset = 0.6
    expect(ctxCalls.clearRect).toBe(1)
    expect(ctxCalls.drawImage).toBe(0)
    expect(renderer.getCurrentCueMetadata()).toBeNull()
    expect(renderer.getStats().currentIndex).toBe(-1)
    expect(cueChanges.at(-1)).toBeNull()

    renderer.dispose()
  })
})
