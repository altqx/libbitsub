import { ensureImageDataPolyfill } from './compatibility/imagedata-polyfill'

export const DEFAULT_DOM_GLOBAL_KEYS = [
  'Worker',
  'window',
  'document',
  'ResizeObserver',
  'requestAnimationFrame',
  'cancelAnimationFrame',
  'ImageData'
] as const

export function saveGlobals(keys: readonly string[]): () => void {
  const saved = keys.map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  return () => {
    for (const [key, descriptor] of saved) {
      if (descriptor) {
        Object.defineProperty(globalThis, key, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, key)
      }
    }
  }
}

export interface MockContext2D {
  clearRect(): void
  save(): void
  restore(): void
  putImageData(imageData: ImageData): void
  drawImage(): void
  globalAlpha: number
}

export interface MockContext2DOptions {
  onClearRect?: () => void
  onPutImageData?: (imageData: ImageData) => void
  onDrawImage?: () => void
}

export function createMockContext2D(options: MockContext2DOptions = {}): MockContext2D {
  return {
    clearRect() {
      options.onClearRect?.()
    },
    save() {},
    restore() {},
    putImageData(imageData: ImageData) {
      options.onPutImageData?.(imageData)
    },
    drawImage() {
      options.onDrawImage?.()
    },
    globalAlpha: 1
  }
}

export interface RendererDomHarnessOptions {
  worker?: unknown | 'delete'
  window?: Record<string, unknown>
  context2d?: MockContext2D
  webgl2Context?: Record<string, unknown> | null
  canvasWidth?: number
  canvasHeight?: number
  strictCanvasTag?: boolean
  transferControlToOffscreen?: boolean
  requestAnimationFrame?: (cb: FrameRequestCallback) => number
  cancelAnimationFrame?: (id: number) => void
  imageData?: boolean
  extraKeys?: readonly string[]
}

export interface RendererDomHarness {
  context2d: MockContext2D
  restore(): void
}

export function installRendererDomHarness(options: RendererDomHarnessOptions = {}): RendererDomHarness {
  const keys = options.extraKeys
    ? Array.from(new Set([...DEFAULT_DOM_GLOBAL_KEYS, ...options.extraKeys]))
    : DEFAULT_DOM_GLOBAL_KEYS
  const restore = saveGlobals(keys)
  const context2d = options.context2d ?? createMockContext2D()
  const canvasWidth = options.canvasWidth ?? 0
  const canvasHeight = options.canvasHeight ?? 0

  if (options.worker === 'delete') {
    Reflect.deleteProperty(globalThis, 'Worker')
  } else if ('worker' in options) {
    Object.defineProperty(globalThis, 'Worker', {
      configurable: true,
      writable: true,
      enumerable: true,
      value: options.worker
    })
  }

  Object.assign(globalThis, {
    window: {
      devicePixelRatio: 1,
      getComputedStyle: () => ({ position: 'static' }),
      ...options.window
    },
    document: {
      createElement: (tag: string) => {
        if (options.strictCanvasTag && tag !== 'canvas') {
          throw new Error(`Unexpected element: ${tag}`)
        }
        const canvas: Record<string, unknown> = {
          width: canvasWidth,
          height: canvasHeight,
          style: {},
          parentElement: null,
          parentNode: null,
          getContext: (kind: string) => {
            if (kind === '2d') return context2d
            if (kind === 'webgl2' && options.webgl2Context !== undefined) return options.webgl2Context
            return null
          }
        }
        if (options.transferControlToOffscreen) {
          canvas.transferControlToOffscreen = () => ({})
        }
        return canvas
      }
    },
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
    requestAnimationFrame: options.requestAnimationFrame ?? (() => 1),
    cancelAnimationFrame: options.cancelAnimationFrame ?? (() => {})
  })

  if (options.imageData !== false) {
    ensureImageDataPolyfill()
  }

  return { context2d, restore }
}

export interface MockVideoElement extends HTMLVideoElement {
  fire(type: string): void
  emit(type: string): void
  tick(mediaTime: number): void
}

export interface MockVideoOptions {
  width?: number
  height?: number
  currentTime?: number
  paused?: boolean
  withParent?: boolean
  withVideoFrameCallback?: boolean
}

export function createMockVideo(options: MockVideoOptions = {}): MockVideoElement {
  const width = options.width ?? 1920
  const height = options.height ?? 1080
  const listeners = new Map<string, Set<() => void>>()
  let frameCallback: ((now: number, metadata: { mediaTime: number; presentedFrames: number }) => void) | null = null
  let presented = 0

  const fire = (type: string) => {
    for (const listener of listeners.get(type) ?? []) listener()
  }

  const video: Record<string, unknown> = {
    currentTime: options.currentTime ?? 0,
    paused: options.paused ?? true,
    ended: false,
    videoWidth: width,
    videoHeight: height,
    addEventListener(type: string, listener: () => void) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(listener)
    },
    removeEventListener(type: string, listener: () => void) {
      listeners.get(type)?.delete(listener)
    },
    getBoundingClientRect: () => ({ x: 0, y: 0, left: 0, top: 0, width, height }),
    fire,
    emit: fire,
    tick(mediaTime: number) {
      const pending = frameCallback
      frameCallback = null
      pending?.(0, { mediaTime, presentedFrames: ++presented })
    }
  }

  if (options.withParent !== false) {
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
    video.parentElement = parent
  }

  if (options.withVideoFrameCallback) {
    video.requestVideoFrameCallback = (cb: typeof frameCallback) => {
      frameCallback = cb
      return 1
    }
    video.cancelVideoFrameCallback = () => {
      frameCallback = null
    }
  }

  return video as unknown as MockVideoElement
}

export function concatBytes(...parts: Uint8Array[]): Uint8Array {
  const total = parts.reduce((sum, part) => sum + part.byteLength, 0)
  const out = new Uint8Array(total)
  let offset = 0
  for (const part of parts) {
    out.set(part, offset)
    offset += part.byteLength
  }
  return out
}

export function pgsSegment(pts90k: number, type: number, payload: ArrayLike<number>): Uint8Array {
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

export function pgsEndDisplaySet(pts90k: number): Uint8Array {
  return pgsSegment(pts90k, 0x80, [])
}

export function dvbSegment(type: number, data: number[]): number[] {
  return [0x0f, type, 0, 1, (data.length >>> 8) & 0xff, data.length & 0xff, ...data]
}

export function dvbClearCue(pts90k: number): Uint8Array {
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
