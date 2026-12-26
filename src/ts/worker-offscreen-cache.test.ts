import { describe, expect, test } from 'bun:test'

import { ensureImageDataPolyfill } from './compatibility/imagedata-polyfill'
import { convertFrameData } from './utils'
import { createWorkerScript } from './worker'

ensureImageDataPolyfill()

interface MockCanvas2D {
  putImageDataCalls: Array<{ width: number; height: number; pixels: Uint8ClampedArray }>
  drawImageCalls: Array<{ source: MockOffscreenCanvas; args: number[] }>
  clearRectCalls: number
  globalAlpha: number
  clearRect(): void
  save(): void
  restore(): void
  putImageData(imageData: ImageData, dx: number, dy: number): void
  drawImage(source: MockOffscreenCanvas, ...args: number[]): void
}

class MockOffscreenCanvas {
  static created: MockOffscreenCanvas[] = []
  width: number
  height: number
  readonly ctx: MockCanvas2D

  constructor(width: number, height: number) {
    this.width = width
    this.height = height
    const ctx: MockCanvas2D = {
      putImageDataCalls: [],
      drawImageCalls: [],
      clearRectCalls: 0,
      globalAlpha: 1,
      clearRect() {
        ctx.clearRectCalls += 1
      },
      save() {},
      restore() {},
      putImageData(imageData: ImageData) {
        // Snapshot pixels synchronously just like the real 2D canvas does before returning.
        ctx.putImageDataCalls.push({
          width: imageData.width,
          height: imageData.height,
          pixels: new Uint8ClampedArray(imageData.data)
        })
      },
      drawImage(source: MockOffscreenCanvas, ...args: number[]) {
        ctx.drawImageCalls.push({ source, args })
      }
    }
    this.ctx = ctx
    MockOffscreenCanvas.created.push(this)
  }

  getContext(type: string) {
    return type === '2d' ? this.ctx : null
  }
}

interface MockWorkerHarness {
  send(request: Record<string, unknown>): Promise<Record<string, unknown>>
  counts: {
    pgsRenders: number
    dvbRenders: number
    vobSubRenders: number
    fallbackRgbaCopies: number
    framesFreed: number
  }
  wasmMemory: WebAssembly.Memory
  growOnNextRender: boolean
}

async function createWorkerHarness(): Promise<MockWorkerHarness> {
  MockOffscreenCanvas.created = []

  const wasmMemory = new WebAssembly.Memory({ initial: 2, maximum: 64 })
  const counts = {
    pgsRenders: 0,
    dvbRenders: 0,
    vobSubRenders: 0,
    fallbackRgbaCopies: 0,
    framesFreed: 0
  }

  const harnessState = { growOnNextRender: false }

  function writePixelBlockToWasm(offset: number, width: number, height: number, r: number, g: number, b: number) {
    const len = width * height * 4
    const view = new Uint8Array(wasmMemory.buffer, offset, len)
    for (let i = 0; i < len; i += 4) {
      view[i] = r
      view[i + 1] = g
      view[i + 2] = b
      view[i + 3] = 255
    }
    return { ptr: offset, len }
  }

  const mockWasmModule = {
    async default() {
      return { memory: wasmMemory }
    },
    PgsParser: class {
      count = 24
      screenWidth = 1920
      screenHeight = 1080
      lastRenderIssue = ''
      parse() {
        return this.count
      }
      reset() {}
      feed() {
        return 1
      }
      finishFeed() {
        return this.count
      }
      getTimestamps() {
        return new Float64Array(this.count)
      }
      getTimestampsFrom() {
        return new Float64Array([1000])
      }
      clearCache() {}
      free() {}
      renderAtIndex(index: number) {
        counts.pgsRenders += 1
        if (harnessState.growOnNextRender) {
          // Force linear memory growth (detaches any previously held ArrayBuffer!).
          wasmMemory.grow(4)
          harnessState.growOnNextRender = false
        }
        const width = 40
        const height = 20
        const { ptr, len } = writePixelBlockToWasm(4096, width, height, (index * 17) & 0xff, 120, 200)
        return {
          width: 1920,
          height: 1080,
          compositionCount: 1,
          getCompositionCount: () => 1,
          getCompositionX: () => 100 + index,
          getCompositionY: () => 800,
          getCompositionWidth: () => width,
          getCompositionHeight: () => height,
          getCompositionRgbaPtr: () => ptr,
          getCompositionRgbaLen: () => len,
          getCompositionRgba: () => {
            counts.fallbackRgbaCopies += 1
            return new Uint8Array(wasmMemory.buffer.slice(ptr, ptr + len))
          },
          free: () => {
            counts.framesFreed += 1
          }
        }
      }
    },
    DvbParser: class {
      count = 8
      screenWidth = 1920
      screenHeight = 1080
      lastRenderIssue = ''
      parse() {
        return this.count
      }
      reset() {}
      feed() {
        return 1
      }
      finishFeed() {
        return this.count
      }
      getTimestamps() {
        return new Float64Array(this.count)
      }
      getEndTimestamps() {
        return new Float64Array(this.count)
      }
      getTimestampsFrom() {
        return new Float64Array([1000])
      }
      getEndTimestampsFrom() {
        return new Float64Array([2000])
      }
      clearCache() {}
      free() {}
      renderAtIndex(index: number) {
        counts.dvbRenders += 1
        const width = 32
        const height = 16
        const { ptr, len } = writePixelBlockToWasm(8192, width, height, 200, (index * 31) & 0xff, 50)
        return {
          width: 1920,
          height: 1080,
          compositionCount: 1,
          getCompositionCount: () => 1,
          getCompositionX: () => 50,
          getCompositionY: () => 900,
          getCompositionWidth: () => width,
          getCompositionHeight: () => height,
          getCompositionRgbaPtr: () => ptr,
          getCompositionRgbaLen: () => len,
          getCompositionRgba: () => {
            counts.fallbackRgbaCopies += 1
            return new Uint8Array(wasmMemory.buffer.slice(ptr, ptr + len))
          },
          free: () => {
            counts.framesFreed += 1
          }
        }
      }
    },
    VobSubParser: class {
      count = 10
      screenWidth = 720
      screenHeight = 480
      language = 'en'
      trackId = '0'
      hasIdxMetadata = true
      hasSubData = true
      lastRenderIssue = ''
      loadFromData() {}
      loadFromIdx() {
        this.hasSubData = false
      }
      attachSubData() {
        this.hasSubData = true
      }
      getTimestamps() {
        return new Float64Array(this.count)
      }
      clearCache() {}
      setDebandEnabled() {}
      setDebandThreshold() {}
      setDebandRange() {}
      free() {}
      renderAtIndex(index: number) {
        counts.vobSubRenders += 1
        const width = 24
        const height = 12
        const { ptr, len } = writePixelBlockToWasm(12288, width, height, 10, 20, (index * 23) & 0xff)
        return {
          screenWidth: 720,
          screenHeight: 480,
          x: 200,
          y: 380,
          width,
          height,
          getRgbaPtr: () => ptr,
          getRgbaLen: () => len,
          getRgba: () => {
            counts.fallbackRgbaCopies += 1
            return new Uint8Array(wasmMemory.buffer.slice(ptr, ptr + len))
          },
          free: () => {
            counts.framesFreed += 1
          }
        }
      }
    }
  }

  // Run the generated worker script inside an isolated function scope with injected mocks.
  const script = createWorkerScript().replace('const mod = await import(jsGlueUrl);', 'const mod = __mockWasmModule;')

  const posted: Array<Record<string, unknown>> = []
  const selfObj: Record<string, unknown> = {
    postMessage(msg: Record<string, unknown>) {
      posted.push(msg)
    }
  }

  const factory = new Function('self', 'OffscreenCanvas', '__mockWasmModule', script)
  factory(selfObj, MockOffscreenCanvas, mockWasmModule)

  const onmessage = selfObj.onmessage as (event: { data: Record<string, unknown> }) => Promise<void>
  let nextId = 1

  const send = async (request: Record<string, unknown>) => {
    const id = nextId++
    const before = posted.length
    await onmessage({ data: { _id: id, ...request } })
    const response = posted.slice(before).find((m) => m._id === id)
    if (!response) throw new Error(`No response posted for ${String(request.type)}`)
    return response
  }

  await send({ type: 'init', wasmUrl: 'https://example.test/libbitsub_bg.wasm' })

  return {
    send,
    counts,
    wasmMemory,
    get growOnNextRender() {
      return harnessState.growOnNextRender
    },
    set growOnNextRender(value: boolean) {
      harnessState.growOnNextRender = value
    }
  }
}

const DEFAULT_SETTINGS = {
  scale: 1,
  aspectMode: 'contain',
  verticalOffset: 0,
  horizontalOffset: 0,
  horizontalAlign: 'center',
  bottomPadding: 0,
  safeArea: 0,
  opacity: 1
}

describe('Worker OffscreenCanvas zero-copy view & bounded LRU cache', () => {
  test('serves settings/resize ticks from cache with zero extra WASM renders or putImageData copies', async () => {
    const harness = await createWorkerHarness()
    const sessionId = 'pgs-cache-hit'
    await harness.send({ type: 'loadPgs', sessionId, data: new ArrayBuffer(16) })

    const mainCanvas = new MockOffscreenCanvas(1920, 1080)
    await harness.send({ type: 'attachOffscreenCanvas', sessionId, canvas: mainCanvas })

    // First present: cache miss -> 1 WASM render, 0 JS fallback copies, 1 frame freed synchronously
    const first = await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 3,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(first.status).toBe('rendered')
    expect(harness.counts.pgsRenders).toBe(1)
    expect(harness.counts.fallbackRgbaCopies).toBe(0)
    expect(harness.counts.framesFreed).toBe(1)

    // Verify exact RGBA bytes uploaded directly from WASM linear memory
    const cachedCanvas = mainCanvas.ctx.drawImageCalls[0]!.source
    expect(cachedCanvas.width).toBe(40)
    expect(cachedCanvas.height).toBe(20)
    expect(cachedCanvas.ctx.putImageDataCalls).toHaveLength(1)
    expect(Array.from(cachedCanvas.ctx.putImageDataCalls[0]!.pixels.subarray(0, 4))).toEqual([51, 120, 200, 255])

    // Next 60 settings/resize ticks: 100% cache hits!
    for (let i = 0; i < 60; i++) {
      const res = await harness.send({
        type: 'presentOffscreen',
        sessionId,
        format: 'pgs',
        index: 3,
        canvasWidth: 1280 + i,
        canvasHeight: 720,
        displaySettings: { ...DEFAULT_SETTINGS, scale: 0.8 + i * 0.01, opacity: 0.9 }
      })
      expect(res.status).toBe('rendered')
    }
    expect(harness.counts.pgsRenders).toBe(1)
    expect(harness.counts.fallbackRgbaCopies).toBe(0)
    expect(cachedCanvas.ctx.putImageDataCalls).toHaveLength(1)
    expect(mainCanvas.ctx.drawImageCalls).toHaveLength(61)
  })

  test('evicts LRU entries beyond 16 frames and releases cached OffscreenCanvas backing stores', async () => {
    const harness = await createWorkerHarness()
    const sessionId = 'pgs-lru-evict'
    await harness.send({ type: 'loadPgs', sessionId, data: new ArrayBuffer(16) })

    const mainCanvas = new MockOffscreenCanvas(1920, 1080)
    await harness.send({ type: 'attachOffscreenCanvas', sessionId, canvas: mainCanvas })

    // Fill cache with 16 unique frames (indices 0..15)
    for (let i = 0; i < 16; i++) {
      await harness.send({
        type: 'presentOffscreen',
        sessionId,
        format: 'pgs',
        index: i,
        canvasWidth: 1920,
        canvasHeight: 1080,
        displaySettings: DEFAULT_SETTINGS
      })
    }
    expect(harness.counts.pgsRenders).toBe(16)
    const canvasForCue0 = mainCanvas.ctx.drawImageCalls[0]!.source
    const canvasForCue1 = mainCanvas.ctx.drawImageCalls[1]!.source

    // Touch cue 0 so cue 1 becomes the LRU victim
    await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 0,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.pgsRenders).toBe(16)

    // Present cue 16 -> must evict cue 1 (not cue 0!) and shrink cue 1's canvas to 0x0
    await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 16,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.pgsRenders).toBe(17)
    expect(canvasForCue0.width).toBe(40)
    expect(canvasForCue1.width).toBe(0)
    expect(canvasForCue1.height).toBe(0)

    // Re-presenting cue 1 must miss and re-render
    await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 1,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.pgsRenders).toBe(18)
  })

  test('invalidates offscreen LRU cache on clearCache, reset, deband changes, and detach', async () => {
    const harness = await createWorkerHarness()
    const vobSession = 'vob-invalidation'
    await harness.send({
      type: 'loadVobSub',
      sessionId: vobSession,
      idxContent: 'size: 720x480',
      subData: new ArrayBuffer(16)
    })
    const vobCanvas = new MockOffscreenCanvas(720, 480)
    await harness.send({ type: 'attachOffscreenCanvas', sessionId: vobSession, canvas: vobCanvas })

    const presentVob = () =>
      harness.send({
        type: 'presentOffscreen',
        sessionId: vobSession,
        format: 'vobsub',
        index: 0,
        canvasWidth: 720,
        canvasHeight: 480,
        displaySettings: DEFAULT_SETTINGS
      })

    await presentVob()
    expect(harness.counts.vobSubRenders).toBe(1)
    await presentVob()
    expect(harness.counts.vobSubRenders).toBe(1) // cache hit

    for (const invalidation of [
      { type: 'clearVobSubCache', sessionId: vobSession },
      { type: 'setVobSubDebandEnabled', sessionId: vobSession, enabled: false },
      { type: 'setVobSubDebandThreshold', sessionId: vobSession, threshold: 32 },
      { type: 'setVobSubDebandRange', sessionId: vobSession, range: 8 },
      { type: 'attachVobSubData', sessionId: vobSession, subData: new ArrayBuffer(16) }
    ]) {
      const before = harness.counts.vobSubRenders
      await harness.send(invalidation)
      await presentVob()
      expect(harness.counts.vobSubRenders).toBe(before + 1)
    }

    // DVB reset & clearDvbCache invalidation
    const dvbSession = 'dvb-invalidation'
    await harness.send({ type: 'loadDvb', sessionId: dvbSession, data: new ArrayBuffer(16) })
    const dvbCanvas = new MockOffscreenCanvas(1920, 1080)
    await harness.send({ type: 'attachOffscreenCanvas', sessionId: dvbSession, canvas: dvbCanvas })

    await harness.send({
      type: 'presentOffscreen',
      sessionId: dvbSession,
      format: 'dvb',
      index: 0,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.dvbRenders).toBe(1)

    await harness.send({ type: 'resetDvb', sessionId: dvbSession })
    await harness.send({
      type: 'presentOffscreen',
      sessionId: dvbSession,
      format: 'dvb',
      index: 0,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.dvbRenders).toBe(2)

    await harness.send({ type: 'clearDvbCache', sessionId: dvbSession })
    await harness.send({
      type: 'presentOffscreen',
      sessionId: dvbSession,
      format: 'dvb',
      index: 0,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(harness.counts.dvbRenders).toBe(3)
  })

  test('remains safe when WASM linear memory grows and detaches previous ArrayBuffer', async () => {
    const harness = await createWorkerHarness()
    const sessionId = 'wasm-memory-grow'
    await harness.send({ type: 'loadPgs', sessionId, data: new ArrayBuffer(16) })
    const canvas = new MockOffscreenCanvas(1920, 1080)
    await harness.send({ type: 'attachOffscreenCanvas', sessionId, canvas })

    const oldBuffer = harness.wasmMemory.buffer
    const first = await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 0,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(first.status).toBe('rendered')

    // Next render grows WASM linear memory, detaching oldBuffer!
    harness.growOnNextRender = true
    const second = await harness.send({
      type: 'presentOffscreen',
      sessionId,
      format: 'pgs',
      index: 2,
      canvasWidth: 1920,
      canvasHeight: 1080,
      displaySettings: DEFAULT_SETTINGS
    })
    expect(second.status).toBe('rendered')
    expect(harness.wasmMemory.buffer).not.toBe(oldBuffer)
    expect(oldBuffer.byteLength).toBe(0) // detached!
    expect(harness.counts.fallbackRgbaCopies).toBe(0)

    const uploaded = canvas.ctx.drawImageCalls[1]!.source.ctx.putImageDataCalls[0]!
    expect(Array.from(uploaded.pixels.subarray(0, 4))).toEqual([34, 120, 200, 255])
  })

  test('convertFrameData honors preTrimmed frames without altering pixels or coordinates', () => {
    const rgba = new Uint8Array([255, 10, 20, 255, 30, 40, 50, 255])
    const preTrimmed = convertFrameData({
      width: 1920,
      height: 1080,
      preTrimmed: true,
      compositions: [{ rgba, x: 120, y: 800, width: 2, height: 1 }]
    })
    const legacy = convertFrameData({
      width: 1920,
      height: 1080,
      compositions: [{ rgba, x: 120, y: 800, width: 2, height: 1 }]
    })

    expect(preTrimmed.compositionData).toHaveLength(1)
    expect(preTrimmed.compositionData[0]!.x).toBe(legacy.compositionData[0]!.x)
    expect(preTrimmed.compositionData[0]!.y).toBe(legacy.compositionData[0]!.y)
    expect(Array.from(preTrimmed.compositionData[0]!.pixelData.data)).toEqual(
      Array.from(legacy.compositionData[0]!.pixelData.data)
    )
  })
})
