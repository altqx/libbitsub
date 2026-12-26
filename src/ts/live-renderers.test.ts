import { afterAll, beforeAll, describe, expect, spyOn, test } from 'bun:test'
import * as worker from './worker'
import type { WorkerRequest, WorkerResponse } from './types'

type RendererModule = typeof import('./renderers')

const originalWorker = globalThis.Worker
const originalWindow = globalThis.window
const originalDocument = globalThis.document
const originalResizeObserver = globalThis.ResizeObserver
const originalRequestAnimationFrame = globalThis.requestAnimationFrame
const originalCancelAnimationFrame = globalThis.cancelAnimationFrame

let renderers: RendererModule

let drawImageCalls = 0

const context2d = {
  clearRect() {},
  save() {},
  restore() {},
  putImageData() {},
  drawImage() {
    drawImageCalls++
  },
  globalAlpha: 1
}

function pgsSegment(pts90k: number, type: number, payload: number[]): Uint8Array {
  const out = new Uint8Array(13 + payload.length)
  out[0] = 0x50
  out[1] = 0x47
  out[2] = (pts90k >>> 24) & 0xff
  out[3] = (pts90k >>> 16) & 0xff
  out[4] = (pts90k >>> 8) & 0xff
  out[5] = pts90k & 0xff
  out[10] = type
  out[11] = (payload.length >>> 8) & 0xff
  out[12] = payload.length & 0xff
  out.set(payload, 13)
  return out
}

function makeVisiblePgsCue(pts90k: number): Uint8Array {
  const pcs = pgsSegment(
    pts90k,
    0x16,
    [0x07, 0x80, 0x04, 0x38, 0x10, 0x00, 0x01, 0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x64]
  )
  const wds = pgsSegment(pts90k, 0x17, [0x01, 0x00, 0x00, 0x64, 0x00, 0x64, 0x00, 0x02, 0x00, 0x02])
  const pds = pgsSegment(pts90k, 0x14, [0x00, 0x00, 0x01, 0xeb, 0x80, 0x80, 0xff])
  const ods = pgsSegment(
    pts90k,
    0x15,
    [0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x0c, 0x00, 0x02, 0x00, 0x02, 0x01, 0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00]
  )
  const end = pgsSegment(pts90k, 0x80, [])
  const combined = new Uint8Array(pcs.length + wds.length + pds.length + ods.length + end.length)
  let offset = 0
  for (const part of [pcs, wds, pds, ods, end]) {
    combined.set(part, offset)
    offset += part.length
  }
  return combined
}

function concatBytes(...parts: Uint8Array[]): Uint8Array {
  const total = parts.reduce((sum, part) => sum + part.byteLength, 0)
  const out = new Uint8Array(total)
  let offset = 0
  for (const part of parts) {
    out.set(part, offset)
    offset += part.byteLength
  }
  return out
}

function createVideo(): HTMLVideoElement {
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
    currentTime: 0,
    paused: true,
    ended: false,
    videoWidth: 1920,
    videoHeight: 1080,
    parentElement: parent,
    addEventListener() {},
    removeEventListener() {},
    getBoundingClientRect: () => ({ x: 0, y: 0, width: 1920, height: 1080 })
  } as unknown as HTMLVideoElement
}

function pgsEndDisplaySet(pts90k: number): Uint8Array {
  return new Uint8Array([
    0x50,
    0x47,
    (pts90k >>> 24) & 0xff,
    (pts90k >>> 16) & 0xff,
    (pts90k >>> 8) & 0xff,
    pts90k & 0xff,
    0,
    0,
    0,
    0,
    0x80,
    0,
    0
  ])
}

function dvbSegment(type: number, data: number[]): number[] {
  return [0x0f, type, 0, 1, (data.length >>> 8) & 0xff, data.length & 0xff, ...data]
}

function dvbClearCue(pts90k: number): Uint8Array {
  const payload = [0x20, 0, ...dvbSegment(0x10, [5, 0x10]), ...dvbSegment(0x80, []), 0xff]
  return new Uint8Array([
    0x44,
    0x56,
    (pts90k >>> 24) & 0xff,
    (pts90k >>> 16) & 0xff,
    (pts90k >>> 8) & 0xff,
    pts90k & 0xff,
    (payload.length >>> 24) & 0xff,
    (payload.length >>> 16) & 0xff,
    (payload.length >>> 8) & 0xff,
    payload.length & 0xff,
    ...payload
  ])
}

beforeAll(async () => {
  Reflect.deleteProperty(globalThis, 'Worker')
  Object.assign(globalThis, {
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
    cancelAnimationFrame: () => {}
  })

  renderers = await import('./renderers')
  if (!globalThis.ImageData) {
    ;(globalThis as unknown as { ImageData: unknown }).ImageData = class ImageData {
      data: Uint8ClampedArray
      width: number
      height: number
      constructor(data: Uint8ClampedArray | number, width: number, height?: number) {
        if (typeof data === 'number') {
          this.width = data
          this.height = width
          this.data = new Uint8ClampedArray(data * width * 4)
        } else {
          this.data = data
          this.width = width
          this.height = height ?? data.length / (width * 4)
        }
      }
    }
  }
})

afterAll(() => {
  Object.assign(globalThis, {
    Worker: originalWorker,
    window: originalWindow,
    document: originalDocument,
    ResizeObserver: originalResizeObserver,
    requestAnimationFrame: originalRequestAnimationFrame,
    cancelAnimationFrame: originalCancelAnimationFrame
  })
})

describe('live PGS/DVB renderers', () => {
  test('mounts into a custom ShadowRoot, caps DPR, and removes an owned canvas', async () => {
    const children: Array<HTMLCanvasElement> = []
    const host = {
      style: {} as CSSStyleDeclaration,
      getBoundingClientRect: () => ({ x: 20, y: 30, left: 20, top: 30, width: 2000, height: 1200 })
    } as unknown as HTMLElement
    const shadowRoot = {
      host,
      appendChild(canvas: HTMLCanvasElement) {
        children.push(canvas)
        Object.assign(canvas, { parentElement: null, parentNode: shadowRoot })
        return canvas
      },
      removeChild(canvas: HTMLCanvasElement) {
        children.splice(children.indexOf(canvas), 1)
        Object.assign(canvas, { parentElement: null, parentNode: null })
        return canvas
      }
    } as unknown as ShadowRoot
    const video = createVideo()
    video.getBoundingClientRect = () => ({ x: 60, y: 70, left: 60, top: 70, width: 1920, height: 1080 }) as DOMRect
    window.devicePixelRatio = 3

    const backends: string[] = []
    const renderer = new renderers.PgsRenderer({
      video,
      container: shadowRoot,
      devicePixelRatioCap: 1.5,
      backend: 'canvas2d',
      onEvent: (event) => {
        if (event.type === 'renderer-change') backends.push(event.renderer)
      }
    })
    await renderer.flush()

    expect(children).toHaveLength(1)
    expect(children[0].width).toBe(2880)
    expect(children[0].height).toBe(1620)
    expect(children[0].style.left).toBe('40px')
    expect(children[0].style.top).toBe('40px')
    expect(host.style.position).toBe('relative')
    expect(backends).toEqual(['canvas2d'])

    renderer.dispose()
    expect(children).toHaveLength(0)
    window.devicePixelRatio = 1
  })

  test('reuses and preserves a caller-provided canvas in its current container', async () => {
    const children: Array<HTMLCanvasElement> = []
    const container = {
      style: { position: 'relative' } as CSSStyleDeclaration,
      appendChild(canvas: HTMLCanvasElement) {
        children.push(canvas)
        Object.assign(canvas, { parentElement: container, parentNode: container })
        return canvas
      },
      removeChild(canvas: HTMLCanvasElement) {
        children.splice(children.indexOf(canvas), 1)
        Object.assign(canvas, { parentElement: null, parentNode: null })
        return canvas
      }
    }
    const canvas = document.createElement('canvas')
    container.appendChild(canvas)

    const renderer = new renderers.PgsRenderer({
      video: createVideo(),
      canvas,
      backend: 'canvas2d'
    })
    await renderer.flush()

    expect(children).toEqual([canvas])
    expect(canvas.width).toBe(1920)
    expect(canvas.height).toBe(1080)

    renderer.dispose()
    expect(children).toEqual([canvas])
  })

  test('queues PGS chunks immediately, flushes, resets, and remains reusable', async () => {
    const renderer = new renderers.PgsRenderer({ video: createVideo(), offscreenRender: false })
    const cue = pgsEndDisplaySet(90_000)

    expect(await renderer.append(cue.subarray(0, 7))).toBe(0)
    expect(await renderer.append(cue.subarray(7))).toBe(1)
    expect(renderer.getMetadata()?.cueCount).toBe(1)
    expect(await renderer.flush()).toBe(1)

    await renderer.reset()
    expect(renderer.getStats().totalEntries).toBe(0)
    expect(renderer.getCurrentCueMetadata()).toBeNull()
    expect(await renderer.append(cue.buffer)).toBe(1)

    renderer.dispose()
  })

  test('indexes many single-cue chunks incrementally on the main thread', async () => {
    const pgs = new renderers.PgsRenderer({ video: createVideo(), offscreenRender: false })
    const dvb = new renderers.DvbRenderer({ video: createVideo(), offscreenRender: false })
    for (let index = 0; index < 50; index += 1) {
      expect(await pgs.append(pgsEndDisplaySet((index + 1) * 90_000))).toBe(1)
      expect(await dvb.append(dvbClearCue((index + 1) * 90_000))).toBe(1)
    }

    expect(pgs.getMetadata()?.cueCount).toBe(50)
    expect(pgs.getCueMetadata(49)?.startTime).toBe(50_000)
    expect(dvb.getCueMetadata(0)?.endTime).toBe(2000)
    expect(dvb.getCueMetadata(49)?.startTime).toBe(50_000)
    expect(dvb.getCueMetadata(49)?.endTime).toBe(55_000)

    pgs.dispose()
    dvb.dispose()
  })

  test('merges incremental worker timestamp updates', async () => {
    const renderer = new renderers.PgsRenderer({ video: createVideo(), offscreenRender: false })
    await renderer.flush()
    const state = (renderer as any).getWorkerRendererState()
    Object.assign(state, { useWorker: true, workerReady: true, sessionId: 'delta' })

    let count = 0
    const spy = spyOn(worker, 'sendToWorker').mockImplementation(async (request: WorkerRequest) => {
      if (request.type !== 'appendPgs') return { type: 'error', message: 'unexpected' } as WorkerResponse
      const timestampBase = count
      count += 1
      return {
        type: 'pgsProgress',
        count,
        added: 1,
        partial: true,
        metadata: { format: 'pgs', cueCount: count, screenWidth: 0, screenHeight: 0 },
        timestamps: new Float64Array([count * 1000]),
        timestampBase
      } as WorkerResponse
    })

    try {
      for (let index = 0; index < 3; index += 1) await renderer.append(new Uint8Array([1]))
      expect(Array.from(state.timestamps)).toEqual([1000, 2000, 3000])
    } finally {
      spy.mockRestore()
      state.workerReady = false
      state.sessionId = null
      renderer.dispose()
    }
  })

  test('dispose aborts a pending subtitle download without reporting an error', async () => {
    const originalFetch = globalThis.fetch
    let signal: AbortSignal | undefined
    let fetchStarted!: () => void
    const started = new Promise<void>((resolve) => (fetchStarted = resolve))
    globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) => {
      signal = init?.signal ?? undefined
      fetchStarted()
      return new Promise<Response>((_resolve, reject) => {
        signal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')))
      })
    }) as typeof fetch

    const errors: unknown[] = []
    try {
      const renderer = new renderers.PgsRenderer({
        video: createVideo(),
        subUrl: 'https://example.test/track.sup',
        offscreenRender: false,
        onError: (error) => errors.push(error),
        onEvent: (event) => {
          if (event.type === 'error') errors.push(event.error)
        }
      })
      await started
      renderer.dispose()
      await new Promise((resolve) => setTimeout(resolve, 10))

      expect(signal?.aborted).toBe(true)
      expect(errors).toEqual([])
      expect((renderer as any).pgsParser).toBeNull()
    } finally {
      globalThis.fetch = originalFetch
    }
  })

  test('dispose releases a worker session that never became ready', async () => {
    const renderer = new renderers.DvbRenderer({ video: createVideo(), offscreenRender: false })
    await renderer.flush()
    const state = (renderer as any).getWorkerRendererState()
    Object.assign(state, { useWorker: false, workerReady: false, sessionId: 'abandoned' })

    const requests: WorkerRequest[] = []
    const spy = spyOn(worker, 'sendToWorker').mockImplementation(async (request: WorkerRequest) => {
      requests.push(request)
      return { type: 'disposed' } as unknown as WorkerResponse
    })
    try {
      renderer.dispose()
      expect(requests).toContainEqual({ type: 'disposeDvb', sessionId: 'abandoned' })
    } finally {
      spy.mockRestore()
    }
  })

  test('pushes DVB frames and clears all cue timing on reset', async () => {
    const renderer = new renderers.DvbRenderer({ video: createVideo(), offscreenRender: false })
    const cue = dvbClearCue(180_000)

    expect(await renderer.append(cue)).toBe(1)
    expect(renderer.getMetadata()?.cueCount).toBe(1)
    expect(renderer.getCueMetadata(0)?.startTime).toBe(2000)
    expect(await renderer.flush()).toBe(1)

    await renderer.reset()
    expect(renderer.getMetadata()?.cueCount).toBe(0)
    expect(renderer.getStats().totalEntries).toBe(0)

    renderer.dispose()
  })

  test('renders first streaming PGS cue progressively before EOF and avoids duplicate progress events', async () => {
    const originalFetch = globalThis.fetch
    const firstChunk = concatBytes(makeVisiblePgsCue(90_000), pgsEndDisplaySet(360_000))
    const secondChunk = pgsEndDisplaySet(720_000)

    let releaseSecondChunk!: () => void
    const secondChunkGate = new Promise<void>((resolve) => {
      releaseSecondChunk = resolve
    })
    let firstCueDrawn!: () => void
    const firstCueDrawnPromise = new Promise<void>((resolve) => {
      firstCueDrawn = resolve
    })

    const progressLoaded: number[] = []
    let onLoadedCalled = false
    drawImageCalls = 0
    const origDraw = context2d.drawImage
    context2d.drawImage = () => {
      origDraw()
      firstCueDrawn()
    }

    globalThis.fetch = (async () => {
      let step = 0
      const stream = new ReadableStream<Uint8Array>({
        async pull(controller) {
          if (step === 0) {
            step = 1
            controller.enqueue(firstChunk)
            return
          }
          if (step === 1) {
            step = 2
            await secondChunkGate
            controller.enqueue(secondChunk)
            return
          }
          controller.close()
        }
      })
      return new Response(stream, {
        status: 200,
        headers: { 'Content-Length': String(firstChunk.byteLength + secondChunk.byteLength) }
      })
    }) as typeof fetch

    const video = createVideo()
    video.currentTime = 1.5

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/progressive.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (event) => {
        if (event.type === 'load-progress') progressLoaded.push(event.loadedBytes)
      },
      onLoaded: () => {
        onLoadedCalled = true
        loadedDone()
      }
    })

    try {
      // First cue MUST paint BEFORE second chunk is released and BEFORE EOF!
      await firstCueDrawnPromise
      expect(drawImageCalls).toBe(1)
      expect(onLoadedCalled).toBe(false)

      releaseSecondChunk()
      await loadedPromise
      expect(onLoadedCalled).toBe(true)
      expect(renderer.getMetadata()?.cueCount).toBe(3)
      // No duplicate consecutive loadedBytes at the same byte count
      expect(progressLoaded.length).toBeLessThanOrEqual(2)
      expect(progressLoaded.at(-1)).toBe(firstChunk.byteLength + secondChunk.byteLength)
    } finally {
      context2d.drawImage = origDraw
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('does not flash earlier PGS cues while streaming when playback is past the indexed range', async () => {
    const originalFetch = globalThis.fetch
    // Pad middle chunks past ChunkCoalescer's 256 KiB batch threshold using O(1)-skipped PGS segments.
    const filler = new Uint8Array(60_000)
    const padChunk = (pts90k: number, data: Uint8Array): Uint8Array => {
      const seg = new Uint8Array(13 + filler.length)
      seg[0] = 0x50
      seg[1] = 0x47
      seg[2] = (pts90k >>> 24) & 0xff
      seg[3] = (pts90k >>> 16) & 0xff
      seg[4] = (pts90k >>> 8) & 0xff
      seg[5] = pts90k & 0xff
      seg[10] = 0x00
      seg[11] = (filler.length >>> 8) & 0xff
      seg[12] = filler.length & 0xff
      return concatBytes(seg, seg, seg, seg, seg, data)
    }

    // Back-to-back visible cues without clearing display sets in between.
    const chunk1 = concatBytes(makeVisiblePgsCue(1 * 90_000), makeVisiblePgsCue(3 * 90_000))
    const chunk2 = padChunk(10 * 90_000, concatBytes(makeVisiblePgsCue(10 * 90_000), makeVisiblePgsCue(20 * 90_000)))
    const chunk3 = padChunk(60 * 90_000, concatBytes(makeVisiblePgsCue(60 * 90_000), makeVisiblePgsCue(65 * 90_000)))
    const chunk4 = makeVisiblePgsCue(120 * 90_000)

    const gates = [0, 1, 2].map(() => {
      let release!: () => void
      const promise = new Promise<void>((resolve) => {
        release = resolve
      })
      return { promise, release }
    })

    const chunkIndexed: number[] = []
    let notifyIndexed: (() => void) | null = null
    const waitForCueCount = (target: number) =>
      new Promise<void>((resolve) => {
        if ((chunkIndexed.at(-1) ?? 0) >= target) {
          resolve()
          return
        }
        notifyIndexed = () => {
          if ((chunkIndexed.at(-1) ?? 0) >= target) {
            notifyIndexed = null
            resolve()
          }
        }
      })

    globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
      if (!String(input).startsWith('https://example.test/')) {
        return originalFetch(input, init)
      }
      let step = 0
      const stream = new ReadableStream<Uint8Array>({
        async pull(controller) {
          if (step === 0) {
            step = 1
            controller.enqueue(chunk1)
            return
          }
          if (step === 1) {
            step = 2
            await gates[0].promise
            controller.enqueue(chunk2)
            return
          }
          if (step === 2) {
            step = 3
            await gates[1].promise
            controller.enqueue(chunk3)
            return
          }
          if (step === 3) {
            step = 4
            await gates[2].promise
            controller.enqueue(chunk4)
            return
          }
          controller.close()
        }
      })
      return Promise.resolve(
        new Response(stream, {
          status: 200,
          headers: {
            'Content-Length': String(chunk1.byteLength + chunk2.byteLength + chunk3.byteLength + chunk4.byteLength)
          }
        })
      )
    }) as typeof fetch

    const video = createVideo()
    video.currentTime = 60.5
    drawImageCalls = 0
    const drawnCueStarts: Array<number | null> = []

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/mid-film.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (event) => {
        if (event.type === 'indexed') {
          chunkIndexed.push(event.metadata.cueCount)
          notifyIndexed?.()
        } else if (event.type === 'cue-change') {
          drawnCueStarts.push(event.cue?.startTime ?? null)
        }
      },
      onLoaded: () => loadedDone()
    })

    try {
      await waitForCueCount(2)
      expect(drawImageCalls).toBe(0)
      expect(renderer.getCurrentCueMetadata()).toBeNull()

      gates[0].release()
      await waitForCueCount(4)
      expect(drawImageCalls).toBe(0)
      expect(renderer.getCurrentCueMetadata()).toBeNull()

      // Chunk 3 brackets currentTime (60.5s is in [60s, 65s)): renders cue 4 progressively before EOF.
      gates[1].release()
      await waitForCueCount(6)
      expect(drawImageCalls).toBe(1)
      expect(renderer.getCurrentCueMetadata()?.startTime).toBe(60_000)
      expect(drawnCueStarts).toEqual([60_000])

      // Final chunk finishes without redrawing cue 4.
      gates[2].release()
      await loadedPromise
      expect(drawImageCalls).toBe(1)
      expect(renderer.getMetadata()?.cueCount).toBe(7)
    } finally {
      gates.forEach((g) => g.release())
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('presents the final PGS cue at EOF when playback is after the last timestamp', async () => {
    const originalFetch = globalThis.fetch
    const chunk1 = makeVisiblePgsCue(10 * 90_000)
    const chunk2 = makeVisiblePgsCue(20 * 90_000)

    let releaseSecond!: () => void
    const secondGate = new Promise<void>((resolve) => {
      releaseSecond = resolve
    })
    let chunk1Indexed!: () => void
    const chunk1IndexedPromise = new Promise<void>((resolve) => {
      chunk1Indexed = resolve
    })

    globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
      if (!String(input).startsWith('https://example.test/')) {
        return originalFetch(input, init)
      }
      let step = 0
      const stream = new ReadableStream<Uint8Array>({
        async pull(controller) {
          if (step === 0) {
            step = 1
            controller.enqueue(chunk1)
            return
          }
          if (step === 1) {
            step = 2
            await secondGate
            controller.enqueue(chunk2)
            return
          }
          controller.close()
        }
      })
      return Promise.resolve(
        new Response(stream, {
          status: 200,
          headers: { 'Content-Length': String(chunk1.byteLength + chunk2.byteLength) }
        })
      )
    }) as typeof fetch

    const video = createVideo()
    video.currentTime = 25
    drawImageCalls = 0

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/after-last.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (event) => {
        if (event.type === 'indexed' && event.metadata.cueCount >= 1) chunk1Indexed()
      },
      onLoaded: () => loadedDone()
    })

    try {
      await chunk1IndexedPromise
      expect(drawImageCalls).toBe(0)
      expect(renderer.getCurrentCueMetadata()).toBeNull()

      releaseSecond()
      await loadedPromise
      expect(drawImageCalls).toBe(1)
      expect(renderer.getCurrentCueMetadata()?.startTime).toBe(20_000)
    } finally {
      releaseSecond()
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('paused live-append does not redraw unchanged active cue or spam loaded events, and redraws when active cue changes', async () => {
    const video = createVideo()
    video.currentTime = 1.5
    drawImageCalls = 0
    let loadedEvents = 0

    const renderer = new renderers.PgsRenderer({
      video,
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (event) => {
        if (event.type === 'loaded') loadedEvents += 1
      }
    })

    try {
      await renderer.append(makeVisiblePgsCue(90_000)) // t=1.0s (active at t=1.5s)
      expect(drawImageCalls).toBe(1)
      expect(loadedEvents).toBe(1)

      // Append 50 future cues that do not change active cue 0
      for (let i = 1; i <= 50; i += 1) {
        await renderer.append(pgsEndDisplaySet((i + 2) * 90_000))
      }

      expect(drawImageCalls).toBe(1)
      expect(loadedEvents).toBe(1)
      expect(renderer.getMetadata()?.cueCount).toBe(51)

      // Seek past cue 50 where no new cue exists yet, then append a cue at t=100s
      video.currentTime = 100.5
      ;(renderer as any).lastRenderedIndex = -1
      await renderer.append(makeVisiblePgsCue(100 * 90_000))
      expect(drawImageCalls).toBe(2)
    } finally {
      renderer.dispose()
    }
  })

  test('PgsRenderer resumes mid-stream drop via Range without RANGE_FALLBACK or re-downloading from byte 0', async () => {
    const originalFetch = globalThis.fetch
    const cue1 = makeVisiblePgsCue(90_000)
    const cue2 = pgsEndDisplaySet(270_000)
    const full = new Uint8Array(cue1.byteLength + cue2.byteLength)
    full.set(cue1, 0)
    full.set(cue2, cue1.byteLength)

    const ranges: Array<string | null> = []
    const warnings: string[] = []
    let wireBytes = 0

    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      const range = new Headers(init?.headers).get('Range')
      ranges.push(range)
      if (!range) {
        let sent = false
        const stream = new ReadableStream<Uint8Array>({
          pull(controller) {
            if (!sent) {
              sent = true
              wireBytes += cue1.byteLength
              controller.enqueue(cue1)
              return
            }
            controller.error(new TypeError('network dropped'))
          }
        })
        return new Response(stream, {
          status: 200,
          headers: { 'Content-Length': String(full.byteLength), 'Accept-Ranges': 'bytes' }
        })
      }

      const start = Number(/bytes=(\d+)-/.exec(range)![1])
      const tail = full.subarray(start)
      wireBytes += tail.byteLength
      return new Response(tail, {
        status: 206,
        headers: {
          'Content-Range': `bytes ${start}-${full.byteLength - 1}/${full.byteLength}`,
          'Content-Length': String(tail.byteLength),
          'Accept-Ranges': 'bytes'
        }
      })
    }) as typeof fetch

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video: createVideo(),
      subUrl: 'https://example.test/resume-pgs.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onWarning: (w) => warnings.push(w.code),
      onLoaded: () => loadedDone()
    })

    try {
      await loadedPromise
      expect(ranges).toEqual([null, `bytes=${cue1.byteLength}-`])
      expect(wireBytes).toBe(full.byteLength)
      expect(warnings).not.toContain('RANGE_FALLBACK')
      expect(renderer.getMetadata()?.cueCount).toBe(2)
    } finally {
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('RANGE_FALLBACK falls back to non-range GET (preferRange:false) when explicit rangeRequests fails', async () => {
    const originalFetch = globalThis.fetch
    const cue = makeVisiblePgsCue(90_000)
    // Pad cue so it exceeds 2 MiB threshold? Use a 2.1 MiB valid PGS buffer or fail range request directly!
    const padded = new Uint8Array(2 * 1024 * 1024 + cue.byteLength)
    padded.set(cue, 0)

    const seenRanges: Array<string | null> = []
    const warnings: string[] = []

    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      const range = new Headers(init?.headers).get('Range')
      seenRanges.push(range)
      if (range === 'bytes=0-0') {
        return new Response(padded.subarray(0, 1), {
          status: 206,
          headers: {
            'Content-Range': `bytes 0-0/${padded.byteLength}`,
            'Content-Length': '1',
            'Accept-Ranges': 'bytes'
          }
        })
      }
      if (range) {
        // Non-retryable 403 on range chunk forces RANGE_FALLBACK
        return new Response('forbidden range', { status: 403 })
      }
      return new Response(padded, {
        status: 200,
        headers: { 'Content-Length': String(padded.byteLength) }
      })
    }) as typeof fetch

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video: createVideo(),
      subUrl: 'https://example.test/range-fallback.sup',
      rangeRequests: true,
      backend: 'canvas2d',
      offscreenRender: false,
      onWarning: (w) => warnings.push(w.code),
      onLoaded: () => loadedDone()
    })

    try {
      await loadedPromise
      expect(warnings).toContain('RANGE_FALLBACK')
      // Final fallback request MUST have NO Range header (preferRange: false)
      expect(seenRanges.at(-1)).toBeNull()
    } finally {
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('VobSubRenderer fetches .idx and .sub in parallel and aborts .sub if .idx fails', async () => {
    const originalFetch = globalThis.fetch
    const startedUrls: string[] = []
    let subAborted = false
    let resolveIdx!: (resp: Response) => void

    globalThis.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      startedUrls.push(url)
      if (url.endsWith('.idx')) {
        return new Promise<Response>((resolve) => {
          resolveIdx = resolve
        })
      }
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          subAborted = true
          reject(new DOMException('Aborted', 'AbortError'))
        })
      })
    }) as typeof fetch

    let errorDone!: () => void
    const errorPromise = new Promise<void>((resolve) => {
      errorDone = resolve
    })

    const renderer = new renderers.VobSubRenderer({
      video: createVideo(),
      idxUrl: 'https://example.test/movie.idx',
      subUrl: 'https://example.test/movie.sub',
      backend: 'canvas2d',
      offscreenRender: false,
      onError: () => errorDone()
    })

    try {
      await new Promise((r) => setTimeout(r, 10))
      expect(startedUrls).toContain('https://example.test/movie.idx')
      expect(startedUrls).toContain('https://example.test/movie.sub')
      expect(subAborted).toBe(false)

      // Returning non-retryable 404 for .idx must immediately abort the in-flight .sub fetch
      resolveIdx(new Response('not found', { status: 404 }))
      await errorPromise
      expect(subAborted).toBe(true)
    } finally {
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('PgsParser and DvbParser feed() preserve earlier cueMetadataCache entries while updating previous last cue', async () => {
    const { PgsParser, DvbParser } = await import('./parsers')
    const { initWasm } = await import('./wasm')
    await initWasm()

    const pgs = new PgsParser()
    pgs.feed(pgsEndDisplaySet(90_000)) // cue 0: start=1000ms
    const cue0Initial = pgs.getCueMetadata(0)
    expect(cue0Initial?.startTime).toBe(1000)

    pgs.feed(pgsEndDisplaySet(180_000)) // cue 1: start=2000ms -> updates cue 0 endTime to 2000ms
    const cue0AfterCue1 = pgs.getCueMetadata(0)
    expect(cue0AfterCue1?.endTime).toBe(2000)
    expect(cue0AfterCue1).not.toBe(cue0Initial)

    pgs.feed(pgsEndDisplaySet(270_000)) // cue 2: start=3000ms -> cue 0 cache entry MUST stay intact!
    expect(pgs.getCueMetadata(0)).toBe(cue0AfterCue1)
    pgs.dispose()

    const dvb = new DvbParser()
    dvb.feed(dvbClearCue(90_000)) // cue 0: start=1000ms, end=6000ms
    const dvb0Initial = dvb.getCueMetadata(0)
    expect(dvb0Initial?.endTime).toBe(6000)

    dvb.feed(dvbClearCue(180_000)) // cue 1: start=2000ms -> shortens cue 0 endTime to 2000ms
    const dvb0AfterCue1 = dvb.getCueMetadata(0)
    expect(dvb0AfterCue1?.endTime).toBe(2000)

    dvb.feed(dvbClearCue(270_000)) // cue 2: start=3000ms -> cue 0 cache entry MUST stay intact!
    expect(dvb.getCueMetadata(0)).toBe(dvb0AfterCue1)
    dvb.dispose()
  })

  test('PgsRenderer cleanly resets parser on mid-stream ETag change without double-feeding cues', async () => {
    const originalFetch = globalThis.fetch
    const v1Cue1 = makeVisiblePgsCue(90_000) // t=1s
    const v1Cue2 = pgsEndDisplaySet(180_000) // t=2s
    const v2Cue1 = makeVisiblePgsCue(450_000) // t=5s
    const v2Cue2 = pgsEndDisplaySet(540_000) // t=6s
    const v2Full = new Uint8Array(v2Cue1.byteLength + v2Cue2.byteLength)
    v2Full.set(v2Cue1, 0)
    v2Full.set(v2Cue2, v2Cue1.byteLength)

    let phase = 0
    const progressLoaded: number[] = []
    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      const range = new Headers(init?.headers).get('Range')
      if (phase === 0) {
        phase = 1
        let sent = false
        const stream = new ReadableStream<Uint8Array>({
          pull(controller) {
            if (!sent) {
              sent = true
              controller.enqueue(v1Cue1)
              return
            }
            controller.error(new TypeError('drop after cue 1'))
          }
        })
        return new Response(stream, {
          status: 200,
          headers: {
            'Content-Length': String(v1Cue1.byteLength + v1Cue2.byteLength),
            'Accept-Ranges': 'bytes',
            ETag: '"v1"'
          }
        })
      }
      if (phase === 1 && range) {
        phase = 2
        return new Response(v2Cue2, {
          status: 206,
          headers: {
            'Content-Range': `bytes ${v1Cue1.byteLength}-${v1Cue1.byteLength + v2Cue2.byteLength - 1}/${v2Full.byteLength}`,
            ETag: '"v2"'
          }
        })
      }
      expect(range).toBeNull()
      return new Response(v2Full, {
        status: 200,
        headers: { 'Content-Length': String(v2Full.byteLength), ETag: '"v2"' }
      })
    }) as typeof fetch

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const renderer = new renderers.PgsRenderer({
      video: createVideo(),
      subUrl: 'https://example.test/etag-swap.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onEvent: (ev) => {
        if (ev.type === 'load-progress') progressLoaded.push(ev.loadedBytes)
      },
      onLoaded: () => loadedDone()
    })

    try {
      await loadedPromise
      // Must contain ONLY v2's 2 cues (5000ms, 6000ms), NOT v1's 1000ms cue!
      expect(renderer.getMetadata()?.cueCount).toBe(2)
      expect(renderer.getCueMetadata(0)?.startTime).toBe(5000)
      expect(renderer.getCueMetadata(1)?.startTime).toBe(6000)
      for (let i = 1; i < progressLoaded.length; i++) {
        expect(progressLoaded[i]).toBeGreaterThanOrEqual(progressLoaded[i - 1])
      }
    } finally {
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('disposing mid-stream after progressive first cue aborts cleanly without errors', async () => {
    const originalFetch = globalThis.fetch
    const firstChunk = concatBytes(makeVisiblePgsCue(90_000), pgsEndDisplaySet(360_000))
    let streamSignal: AbortSignal | undefined
    let firstPainted!: () => void
    const firstPaintedPromise = new Promise<void>((resolve) => {
      firstPainted = resolve
    })

    const origDraw = context2d.drawImage
    context2d.drawImage = () => {
      origDraw()
      firstPainted()
    }

    globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) => {
      streamSignal = init?.signal ?? undefined
      let sent = false
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (!sent) {
            sent = true
            controller.enqueue(firstChunk)
            return
          }
          return new Promise<void>((_resolve, reject) => {
            streamSignal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')))
          })
        }
      })
      return Promise.resolve(new Response(stream, { status: 200 }))
    }) as typeof fetch

    const errors: unknown[] = []
    const video = createVideo()
    video.currentTime = 1.5

    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/dispose-mid.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      onError: (e) => errors.push(e),
      onEvent: (ev) => {
        if (ev.type === 'error') errors.push(ev.error)
      }
    })

    try {
      await firstPaintedPromise
      renderer.dispose()
      await (renderer as any).initPromise
      expect(streamSignal?.aborted).toBe(true)
      expect(errors).toEqual([])
      expect((renderer as any).canvas).toBeNull()
      expect((renderer as any).frameScheduler).toBeNull()
      expect((renderer as any).pgsParser).toBeNull()
    } finally {
      context2d.drawImage = origDraw
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('disposing between first chunk and worker offscreen attach detaches and never starts render loop', async () => {
    const originalFetch = globalThis.fetch
    const firstCue = makeVisiblePgsCue(90_000)
    let resolveAttach!: () => void
    let attachStarted!: () => void
    const attachStartedPromise = new Promise<void>((resolve) => {
      attachStarted = resolve
    })
    const attachGate = new Promise<void>((resolve) => {
      resolveAttach = resolve
    })
    const workerRequests: string[] = []

    const getOrCreateSpy = spyOn(worker, 'getOrCreateWorker').mockResolvedValue({} as Worker)
    const sendSpy = spyOn(worker, 'sendToWorker').mockImplementation(async (request: WorkerRequest) => {
      workerRequests.push(request.type)
      if (request.type === 'beginPgs') {
        return {
          type: 'pgsProgress',
          count: 0,
          added: 0,
          partial: true,
          metadata: { format: 'pgs', cueCount: 0, screenWidth: 1920, screenHeight: 1080 },
          timestamps: new Float64Array(0)
        } as WorkerResponse
      }
      if (request.type === 'appendPgs') {
        return {
          type: 'pgsProgress',
          count: 1,
          added: 1,
          partial: true,
          metadata: { format: 'pgs', cueCount: 1, screenWidth: 1920, screenHeight: 1080 },
          timestamps: new Float64Array([1000]),
          timestampBase: 0
        } as WorkerResponse
      }
      if (request.type === 'attachOffscreenCanvas') {
        attachStarted()
        await attachGate
        return { type: 'offscreenAttached' } as WorkerResponse
      }
      if (request.type === 'detachOffscreenCanvas') {
        return { type: 'offscreenDetached' } as WorkerResponse
      }
      return { type: 'disposed' } as WorkerResponse
    })

    const origCreateElement = document.createElement
    document.createElement = ((tag: string) => {
      const el = origCreateElement(tag) as any
      el.transferControlToOffscreen = () => ({})
      return el
    }) as typeof document.createElement

    globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) => {
      let sent = false
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (!sent) {
            sent = true
            controller.enqueue(firstCue)
            return
          }
          return new Promise<void>((_resolve, reject) => {
            init?.signal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')))
          })
        }
      })
      return Promise.resolve(new Response(stream, { status: 200 }))
    }) as typeof fetch

    const renderer = new renderers.PgsRenderer({
      video: createVideo(),
      subUrl: 'https://example.test/offscreen-race.sup',
      backend: 'worker-offscreen',
      offscreenRender: true
    })
    ;(renderer as any).state.useWorker = true

    try {
      await attachStartedPromise
      // Dispose while attachOffscreenCanvas is still in flight
      renderer.dispose()
      resolveAttach()
      await (renderer as any).initPromise
      await new Promise((r) => setTimeout(r, 10))

      expect(workerRequests).toContain('detachOffscreenCanvas')
      expect((renderer as any).useWorkerOffscreen).toBe(false)
      expect((renderer as any).frameScheduler).toBeNull()
      expect((renderer as any).canvas).toBeNull()
    } finally {
      document.createElement = origCreateElement
      getOrCreateSpy.mockRestore()
      sendSpy.mockRestore()
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('worker failure mid-stream after progressive offscreen attach falls back cleanly to recreated Canvas2D', async () => {
    const originalFetch = globalThis.fetch
    const cue1 = makeVisiblePgsCue(90_000)
    const cue2 = pgsEndDisplaySet(270_000)
    const full = new Uint8Array(cue1.byteLength + cue2.byteLength)
    full.set(cue1, 0)
    full.set(cue2, cue1.byteLength)

    let appendCount = 0
    const workerRequests: string[] = []
    const warnings: string[] = []
    drawImageCalls = 0

    const getOrCreateSpy = spyOn(worker, 'getOrCreateWorker').mockResolvedValue({} as Worker)
    const sendSpy = spyOn(worker, 'sendToWorker').mockImplementation(async (request: WorkerRequest) => {
      workerRequests.push(request.type)
      if (request.type === 'beginPgs') {
        return {
          type: 'pgsProgress',
          count: 0,
          added: 0,
          partial: true,
          metadata: { format: 'pgs', cueCount: 0, screenWidth: 1920, screenHeight: 1080 },
          timestamps: new Float64Array(0)
        } as WorkerResponse
      }
      if (request.type === 'appendPgs') {
        appendCount += 1
        if (appendCount === 1) {
          return {
            type: 'pgsProgress',
            count: 1,
            added: 1,
            partial: true,
            metadata: { format: 'pgs', cueCount: 1, screenWidth: 1920, screenHeight: 1080 },
            timestamps: new Float64Array([1000]),
            timestampBase: 0
          } as WorkerResponse
        }
        // Fail worker on chunk 2 after offscreen canvas was attached!
        return { type: 'error', message: 'worker OOM on chunk 2' } as WorkerResponse
      }
      if (request.type === 'attachOffscreenCanvas') return { type: 'offscreenAttached' } as WorkerResponse
      if (request.type === 'resizeOffscreenCanvas') return { type: 'offscreenResized' } as WorkerResponse
      if (request.type === 'presentOffscreen') {
        return {
          type: 'offscreenPresented',
          status: 'rendered',
          width: 1920,
          height: 1080,
          compositionCount: 1
        } as WorkerResponse
      }
      if (request.type === 'detachOffscreenCanvas') return { type: 'offscreenDetached' } as WorkerResponse
      return { type: 'disposed' } as WorkerResponse
    })

    const origCreateElement = document.createElement
    let createdCanvases = 0
    document.createElement = ((tag: string) => {
      const el = origCreateElement(tag) as any
      createdCanvases += 1
      el.transferControlToOffscreen = () => ({})
      return el
    }) as typeof document.createElement

    let fetchCalls = 0
    globalThis.fetch = (async () => {
      fetchCalls += 1
      if (fetchCalls === 1) {
        let step = 0
        const stream = new ReadableStream<Uint8Array>({
          async pull(controller) {
            if (step === 0) {
              step = 1
              controller.enqueue(cue1)
              return
            }
            if (step === 1) {
              step = 2
              // Give progressive offscreen attach a tick to complete before chunk 2 fails worker
              await new Promise((r) => setTimeout(r, 10))
              controller.enqueue(cue2)
              return
            }
            controller.close()
          }
        })
        return new Response(stream, { status: 200, headers: { 'Content-Length': String(full.byteLength) } })
      }
      return new Response(full, { status: 200, headers: { 'Content-Length': String(full.byteLength) } })
    }) as typeof fetch

    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const video = createVideo()
    video.currentTime = 1.5
    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/worker-mid-fail.sup',
      backend: 'worker-offscreen',
      offscreenRender: true,
      onWarning: (w) => warnings.push(w.code),
      onLoaded: () => loadedDone()
    })
    ;(renderer as any).state.useWorker = true

    try {
      await loadedPromise
      await (renderer as any).initPromise
      expect(warnings).toContain('RANGE_FALLBACK')
      expect(workerRequests).toContain('detachOffscreenCanvas')
      expect((renderer as any).useWorkerOffscreen).toBe(false)
      expect((renderer as any).currentRendererBackend).toBe('canvas2d')
      expect(createdCanvases).toBeGreaterThanOrEqual(2)
      expect(renderer.getMetadata()?.cueCount).toBe(2)
      expect(drawImageCalls).toBeGreaterThanOrEqual(1)
    } finally {
      document.createElement = origCreateElement
      getOrCreateSpy.mockRestore()
      sendSpy.mockRestore()
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })

  test('worker init failure before chunk 1 transitions worker-offscreen to Canvas2D for progressive TTFC before EOF', async () => {
    const originalFetch = globalThis.fetch
    const firstChunk = concatBytes(makeVisiblePgsCue(90_000), pgsEndDisplaySet(360_000))
    const secondChunk = pgsEndDisplaySet(720_000)
    let releaseSecond!: () => void
    const secondGate = new Promise<void>((resolve) => {
      releaseSecond = resolve
    })
    let firstPainted!: () => void
    const firstPaintedPromise = new Promise<void>((resolve) => {
      firstPainted = resolve
    })

    const origDraw = context2d.drawImage
    context2d.drawImage = () => {
      origDraw()
      firstPainted()
    }

    const getOrCreateSpy = spyOn(worker, 'getOrCreateWorker').mockRejectedValue(new Error('worker blocked'))

    globalThis.fetch = (async () => {
      let step = 0
      const stream = new ReadableStream<Uint8Array>({
        async pull(controller) {
          if (step === 0) {
            step = 1
            controller.enqueue(firstChunk)
            return
          }
          if (step === 1) {
            step = 2
            await secondGate
            controller.enqueue(secondChunk)
            return
          }
          controller.close()
        }
      })
      return new Response(stream, { status: 200 })
    }) as typeof fetch

    let onLoadedCalled = false
    let loadedDone!: () => void
    const loadedPromise = new Promise<void>((resolve) => {
      loadedDone = resolve
    })

    const video = createVideo()
    video.currentTime = 1.5
    const renderer = new renderers.PgsRenderer({
      video,
      subUrl: 'https://example.test/worker-fail-early.sup',
      backend: 'worker-offscreen',
      offscreenRender: true,
      onLoaded: () => {
        onLoadedCalled = true
        loadedDone()
      }
    })
    ;(renderer as any).state.useWorker = true

    try {
      // Must transition pendingWorkerOffscreen -> canvas2d and paint cue 0 BEFORE EOF!
      await firstPaintedPromise
      expect(onLoadedCalled).toBe(false)
      expect((renderer as any).currentRendererBackend).toBe('canvas2d')

      releaseSecond()
      await loadedPromise
      expect(renderer.getMetadata()?.cueCount).toBe(3)
    } finally {
      context2d.drawImage = origDraw
      getOrCreateSpy.mockRestore()
      renderer.dispose()
      globalThis.fetch = originalFetch
    }
  })
})
