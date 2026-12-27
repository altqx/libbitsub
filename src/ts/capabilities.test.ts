import { afterEach, expect, test } from 'bun:test'

import { canUseWorkerOffscreenRender, getRuntimeCapabilities, isCanvas2DSupported } from './capabilities'
import { saveGlobals } from './test-harness'
import { resetWebGL2SupportCacheForTests } from './webgl2-renderer'

function withGlobals(overrides: Record<string, unknown>, fn: () => void): void {
  const entries = Object.entries(overrides)
  const restore = saveGlobals(entries.map(([name]) => name))

  try {
    resetWebGL2SupportCacheForTests()
    for (const [name, value] of entries) {
      if (value === undefined) {
        Reflect.deleteProperty(globalThis, name)
      } else {
        Object.defineProperty(globalThis, name, { configurable: true, writable: true, value })
      }
    }
    fn()
  } finally {
    restore()
    resetWebGL2SupportCacheForTests()
  }
}

function createHtmlCanvasElementClass(withTransfer: boolean): { prototype: Record<string, unknown> } {
  class MockHtmlCanvasElement {}
  if (withTransfer) {
    Object.defineProperty(MockHtmlCanvasElement.prototype, 'transferControlToOffscreen', {
      configurable: true,
      value: () => ({})
    })
  }
  return MockHtmlCanvasElement as unknown as { prototype: Record<string, unknown> }
}

function createOffscreenCanvasClass(context2d: object | null): new () => { getContext(): object | null } {
  return class {
    getContext(): object | null {
      return context2d
    }
  }
}

const NO_WEBGPU_OR_WEBGL2 = {
  navigator: {},
  document: {
    createElement: () => ({ getContext: () => null })
  }
}

afterEach(() => {
  resetWebGL2SupportCacheForTests()
})

test('workerOffscreenRender requires worker + OffscreenCanvas + transferControlToOffscreen + OffscreenCanvas 2D', () => {
  const fullSupport = {
    ...NO_WEBGPU_OR_WEBGL2,
    Worker: class {},
    window: globalThis,
    OffscreenCanvas: createOffscreenCanvasClass({}),
    HTMLCanvasElement: createHtmlCanvasElementClass(true)
  }

  withGlobals(fullSupport, () => {
    expect(canUseWorkerOffscreenRender()).toBe(true)
    const caps = getRuntimeCapabilities()
    expect(caps.workerOffscreenRender).toBe(true)
    expect(caps.preferredPresentPath).toBe('worker-offscreen')
    expect(caps.reasons).toEqual(['WebGPU unavailable.', 'WebGL2 unavailable.'])
  })

  for (const missing of [
    { Worker: undefined },
    { OffscreenCanvas: undefined },
    { HTMLCanvasElement: createHtmlCanvasElementClass(false) },
    { OffscreenCanvas: createOffscreenCanvasClass(null) }
  ]) {
    withGlobals({ ...fullSupport, ...missing }, () => {
      expect(canUseWorkerOffscreenRender()).toBe(false)
      expect(getRuntimeCapabilities().workerOffscreenRender).toBe(false)
    })
  }
})

test('preferredPresentPath and reasons reflect each fallback tier deterministically', () => {
  withGlobals({ navigator: { gpu: {} } }, () => {
    const caps = getRuntimeCapabilities()
    expect(caps.webgpu).toBe(true)
    expect(caps.preferredPresentPath).toBe('main-webgpu')
    expect(caps.reasons).toEqual([])
  })

  withGlobals(
    {
      navigator: {},
      document: {
        createElement: () => ({
          getContext: (kind: string) => (kind === 'webgl2' ? {} : null)
        })
      }
    },
    () => {
      const caps = getRuntimeCapabilities()
      expect(caps.webgpu).toBe(false)
      expect(caps.webgl2).toBe(true)
      expect(caps.preferredPresentPath).toBe('main-webgl2')
      expect(caps.reasons).toEqual(['WebGPU unavailable.'])
    }
  )

  withGlobals(
    {
      navigator: {},
      Worker: undefined,
      OffscreenCanvas: undefined,
      HTMLCanvasElement: undefined,
      document: {
        createElement: () => ({
          getContext: (kind: string) => (kind === '2d' ? {} : null)
        })
      }
    },
    () => {
      const caps = getRuntimeCapabilities()
      expect(caps.preferredPresentPath).toBe('main-canvas2d')
      expect(caps.reasons[0]).toBe('WebGPU unavailable.')
      expect(caps.reasons).toContain('WebGL2 unavailable.')
      expect(caps.reasons.some((reason) => /OffscreenCanvas|transferControlToOffscreen|Worker/i.test(reason))).toBe(
        true
      )
    }
  )

  withGlobals(
    {
      ...NO_WEBGPU_OR_WEBGL2,
      Worker: undefined,
      OffscreenCanvas: undefined,
      HTMLCanvasElement: undefined,
      createImageBitmap: undefined
    },
    () => {
      const caps = getRuntimeCapabilities()
      expect(caps.preferredPresentPath).toBe('main-thread')
      expect(caps.reasons[0]).toBe('WebGPU unavailable.')
      expect(caps.reasons).toContain('Canvas2D unavailable.')
      expect(caps.reasons).toContain('No canvas present backend detected.')
    }
  )
})

test('Canvas2D detection falls back to an HTML canvas when OffscreenCanvas lacks 2D', () => {
  withGlobals(
    {
      OffscreenCanvas: createOffscreenCanvasClass(null),
      document: {
        createElement: () => ({ getContext: () => ({}) })
      }
    },
    () => {
      expect(isCanvas2DSupported()).toBe(true)
    }
  )
})

test('getRuntimeCapabilities probes OffscreenCanvas 2D only once', () => {
  let constructorCalls = 0

  withGlobals(
    {
      ...NO_WEBGPU_OR_WEBGL2,
      OffscreenCanvas: class {
        constructor() {
          constructorCalls++
        }

        getContext(): object {
          return {}
        }
      }
    },
    () => {
      getRuntimeCapabilities()
      expect(constructorCalls).toBe(1)
    }
  )
})

test('reports a dedicated reason when Worker OffscreenCanvas lacks a 2D context', () => {
  withGlobals(
    {
      ...NO_WEBGPU_OR_WEBGL2,
      Worker: class {},
      window: globalThis,
      OffscreenCanvas: createOffscreenCanvasClass(null),
      HTMLCanvasElement: createHtmlCanvasElementClass(true)
    },
    () => {
      const caps = getRuntimeCapabilities()
      expect(caps.webgpu).toBe(false)
      expect(caps.webgl2).toBe(false)
      expect(caps.offscreenCanvas2d).toBe(false)
      expect(caps.workerOffscreenRender).toBe(false)
      expect(caps.reasons).toContain(
        'OffscreenCanvas 2D context unavailable; Worker presentation requires Canvas2D in the Worker.'
      )
    }
  )
})
