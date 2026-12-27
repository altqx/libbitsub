import { expect, test } from 'bun:test'

import {
  canUseWorkerOffscreenRender,
  getRuntimeCapabilities,
  isCanvas2DSupported,
  isOffscreenCanvas2DSupported,
  isOffscreenCanvasSupported,
  isTransferControlToOffscreenSupported
} from './capabilities'
import { isWorkerAvailable } from './worker'

test('getRuntimeCapabilities reports a coherent present-path snapshot', () => {
  const caps = getRuntimeCapabilities()

  expect(typeof caps.worker).toBe('boolean')
  expect(typeof caps.offscreenCanvas).toBe('boolean')
  expect(typeof caps.transferControlToOffscreen).toBe('boolean')
  expect(typeof caps.offscreenCanvas2d).toBe('boolean')
  expect(typeof caps.workerOffscreenRender).toBe('boolean')
  expect(typeof caps.webgpu).toBe('boolean')
  expect(typeof caps.webgl2).toBe('boolean')
  expect(typeof caps.canvas2d).toBe('boolean')
  expect(typeof caps.createImageBitmap).toBe('boolean')
  expect(['main-webgpu', 'main-webgl2', 'worker-offscreen', 'main-canvas2d', 'main-thread']).toContain(
    caps.preferredPresentPath
  )
  expect(Array.isArray(caps.reasons)).toBe(true)
})

test('workerOffscreenRender requires worker + OffscreenCanvas + transferControlToOffscreen + OffscreenCanvas 2D', () => {
  const expected =
    isWorkerAvailable() &&
    isOffscreenCanvasSupported() &&
    isTransferControlToOffscreenSupported() &&
    isOffscreenCanvas2DSupported()

  expect(canUseWorkerOffscreenRender()).toBe(expected)
  expect(getRuntimeCapabilities().workerOffscreenRender).toBe(expected)
})

test('reasons only explain blocked better present paths', () => {
  const caps = getRuntimeCapabilities()

  if (caps.preferredPresentPath === 'main-webgpu') {
    expect(caps.reasons).toEqual([])
    return
  }

  expect(caps.reasons.length).toBeGreaterThan(0)
  expect(caps.reasons[0]).toBe('WebGPU unavailable.')

  if (caps.preferredPresentPath === 'main-canvas2d' || caps.preferredPresentPath === 'main-thread') {
    expect(caps.reasons.some((reason) => /OffscreenCanvas|transferControlToOffscreen|Worker/i.test(reason))).toBe(true)
  }
})

function withGlobals(overrides: Record<string, unknown>, fn: () => void): void {
  const entries = Object.entries(overrides)
  const saved = entries.map(([name]) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const)

  try {
    for (const [name, value] of entries) {
      Object.defineProperty(globalThis, name, { configurable: true, value })
    }
    fn()
  } finally {
    for (const [name, descriptor] of saved) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, name)
      }
    }
  }
}

test('Canvas2D detection falls back to an HTML canvas when OffscreenCanvas lacks 2D', () => {
  withGlobals(
    {
      OffscreenCanvas: class {
        getContext(): null {
          return null
        }
      },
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
  class MockHtmlCanvasElement {}
  Object.defineProperty(MockHtmlCanvasElement.prototype, 'transferControlToOffscreen', {
    configurable: true,
    value: () => ({})
  })

  withGlobals(
    {
      Worker: class {},
      window: globalThis,
      OffscreenCanvas: class {
        getContext(): null {
          return null
        }
      },
      HTMLCanvasElement: MockHtmlCanvasElement
    },
    () => {
      const caps = getRuntimeCapabilities()
      expect(caps.offscreenCanvas2d).toBe(false)
      expect(caps.workerOffscreenRender).toBe(false)
      if (!caps.webgpu && !caps.webgl2) {
        expect(caps.reasons).toContain(
          'OffscreenCanvas 2D context unavailable; Worker presentation requires Canvas2D in the Worker.'
        )
      }
    }
  )
})
