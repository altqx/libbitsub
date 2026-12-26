import { afterEach, describe, expect, test } from 'bun:test'
import React from 'react'

import { useBitSub, type UseBitSubOptions } from '../integrations/react'
import { renderFrameData } from './frame-export'
import { PgsRenderer } from './renderers'
import type { SubtitleCompositionData, SubtitleData } from './types'
import { trimTransparentImageData } from './utils'
import { WebGL2Renderer } from './webgl2-renderer'
import { WebGPURenderer } from './webgpu-renderer'

class TestImageData {
  data: Uint8ClampedArray
  width: number
  height: number
  constructor(dataOrWidth: Uint8ClampedArray | number, widthOrHeight: number, height?: number) {
    if (typeof dataOrWidth === 'number') {
      this.width = dataOrWidth
      this.height = widthOrHeight
      this.data = new Uint8ClampedArray(this.width * this.height * 4)
    } else {
      this.data = dataOrWidth
      this.width = widthOrHeight
      this.height = height ?? dataOrWidth.length / (widthOrHeight * 4)
    }
  }
}

const savedGlobals = {
  ImageData: globalThis.ImageData,
  window: globalThis.window,
  document: globalThis.document,
  navigator: globalThis.navigator,
  ResizeObserver: globalThis.ResizeObserver,
  requestAnimationFrame: globalThis.requestAnimationFrame,
  cancelAnimationFrame: globalThis.cancelAnimationFrame,
  Worker: globalThis.Worker,
  fetch: globalThis.fetch,
  GPUBufferUsage: (globalThis as any).GPUBufferUsage,
  GPUTextureUsage: (globalThis as any).GPUTextureUsage,
  GPUShaderStage: (globalThis as any).GPUShaderStage
}

afterEach(() => {
  Object.assign(globalThis, savedGlobals)
})

function installImageData() {
  ;(globalThis as any).ImageData = TestImageData
}

function refTrim(pixels: Uint8ClampedArray, width: number, height: number) {
  let minX = width
  let minY = height
  let maxX = -1
  let maxY = -1
  for (let i = 3; i < pixels.length; i += 4) {
    if (pixels[i] === 0) continue
    const p = (i - 3) >> 2
    const y = Math.floor(p / width)
    const x = p - y * width
    if (x < minX) minX = x
    if (y < minY) minY = y
    if (x > maxX) maxX = x
    if (y > maxY) maxY = y
  }
  if (maxX < minX || maxY < minY) return null
  const tw = maxX - minX + 1
  const th = maxY - minY + 1
  const out = new Uint8ClampedArray(tw * th * 4)
  for (let y = 0; y < th; y++) {
    const start = ((minY + y) * width + minX) * 4
    out.set(pixels.subarray(start, start + tw * 4), y * tw * 4)
  }
  return { offsetX: minX, offsetY: minY, width: tw, height: th, data: out }
}

describe('trimTransparentImageData', () => {
  test('matches reference bit-for-bit across tight, padded, single-pixel, full-width, dirty-RGB, and unaligned buffers', () => {
    installImageData()

    // 1. Fully transparent with dirty RGB channels
    const dirtyEmpty = new Uint8ClampedArray(16 * 8 * 4)
    for (let i = 0; i < dirtyEmpty.length; i += 4) {
      dirtyEmpty[i] = 255
      dirtyEmpty[i + 1] = 128
      dirtyEmpty[i + 2] = 64
      dirtyEmpty[i + 3] = 0
    }
    expect(trimTransparentImageData(dirtyEmpty, 16, 8)).toBeNull()

    // 2. Already-tight 20x10 (zero-copy fast path)
    const tight = new Uint8ClampedArray(20 * 10 * 4)
    for (let i = 0; i < tight.length; i += 4) {
      tight[i] = (i * 3) & 255
      tight[i + 1] = (i * 5) & 255
      tight[i + 2] = (i * 7) & 255
      tight[i + 3] = 255
    }
    const tightRes = trimTransparentImageData(tight, 20, 10)!
    expect(tightRes.offsetX).toBe(0)
    expect(tightRes.offsetY).toBe(0)
    expect(tightRes.pixelData.width).toBe(20)
    expect(tightRes.pixelData.height).toBe(10)
    expect(tightRes.pixelData.data.buffer).toBe(tight.buffer)

    // 3. Full-width horizontal band (triggers single contiguous subarray copy)
    const band = new Uint8ClampedArray(32 * 16 * 4)
    for (let y = 5; y <= 10; y++) {
      for (let x = 0; x < 32; x++) {
        const idx = (y * 32 + x) * 4
        band[idx] = x * 7
        band[idx + 1] = y * 13
        band[idx + 2] = 99
        band[idx + 3] = 180
      }
    }
    const bandExpected = refTrim(band, 32, 16)!
    const bandActual = trimTransparentImageData(band, 32, 16)!
    expect(bandActual.offsetX).toBe(bandExpected.offsetX)
    expect(bandActual.offsetY).toBe(bandExpected.offsetY)
    expect(bandActual.pixelData.width).toBe(bandExpected.width)
    expect(bandActual.pixelData.height).toBe(bandExpected.height)
    expect(Array.from(bandActual.pixelData.data)).toEqual(Array.from(bandExpected.data))

    // 4. L-shape / scattered pixels including middle-row extremes and dirty RGB transparent pixels
    const shapes: Array<[number, number, Array<[number, number, number]>]> = [
      [17, 13, [[0, 0, 1]]],
      [17, 13, [[16, 12, 255]]],
      [17, 13, [[8, 6, 42]]],
      [
        25,
        19,
        [
          [12, 2, 10],
          [15, 2, 20],
          [3, 9, 100],
          [22, 11, 200],
          [14, 16, 50]
        ]
      ]
    ]

    for (const [w, h, pts] of shapes) {
      const buf = new Uint8ClampedArray(w * h * 4)
      // Fill transparent pixels with non-zero RGB to verify alpha-only test (>= 0x01000000)
      for (let i = 0; i < buf.length; i += 4) {
        buf[i] = 200
        buf[i + 1] = 100
        buf[i + 2] = 50
        buf[i + 3] = 0
      }
      for (const [x, y, a] of pts) {
        const idx = (y * w + x) * 4
        buf[idx] = (x * 11) & 255
        buf[idx + 1] = (y * 17) & 255
        buf[idx + 2] = 123
        buf[idx + 3] = a
      }

      const expected = refTrim(buf, w, h)!
      const actual = trimTransparentImageData(buf, w, h)!
      expect(actual.offsetX).toBe(expected.offsetX)
      expect(actual.offsetY).toBe(expected.offsetY)
      expect(actual.pixelData.width).toBe(expected.width)
      expect(actual.pixelData.height).toBe(expected.height)
      expect(Array.from(actual.pixelData.data)).toEqual(Array.from(expected.data))

      // 5. Unaligned byteOffset exercises byte-fallback path
      const unalignedBacking = new ArrayBuffer(buf.byteLength + 6)
      const unalignedView = new Uint8ClampedArray(unalignedBacking, 2, buf.byteLength)
      unalignedView.set(buf)
      const unalignedActual = trimTransparentImageData(unalignedView, w, h)!
      expect(unalignedActual.offsetX).toBe(expected.offsetX)
      expect(unalignedActual.offsetY).toBe(expected.offsetY)
      expect(Array.from(unalignedActual.pixelData.data)).toEqual(Array.from(expected.data))
    }
  })
})

describe('WebGL2Renderer pooling, UV clamping, and no-op updateSize', () => {
  function makeMockGl(withUnpackPremul = true) {
    const uniforms: Record<string, number[]> = {}
    const stats = {
      createTexture: 0,
      deleteTexture: 0,
      texImage2DCalls: [] as Array<{ w: number; h: number }>,
      texSubImage2DCalls: [] as Array<{ w: number; h: number; data: any }>,
      viewportCalls: 0,
      unpackPremulSet: false
    }
    const gl: any = {
      VERTEX_SHADER: 1,
      FRAGMENT_SHADER: 2,
      LINK_STATUS: 3,
      COMPILE_STATUS: 4,
      BLEND: 5,
      ONE: 6,
      ONE_MINUS_SRC_ALPHA: 7,
      TEXTURE_2D: 8,
      TEXTURE0: 9,
      TEXTURE_MIN_FILTER: 10,
      TEXTURE_MAG_FILTER: 11,
      LINEAR: 12,
      TEXTURE_WRAP_S: 13,
      TEXTURE_WRAP_T: 14,
      CLAMP_TO_EDGE: 15,
      RGBA8: 16,
      RGBA: 17,
      UNSIGNED_BYTE: 18,
      COLOR_BUFFER_BIT: 19,
      TRIANGLES: 20,
      UNPACK_ALIGNMENT: 0x0cf5,
      createShader: () => ({}),
      shaderSource() {},
      compileShader() {},
      getShaderParameter: () => true,
      createProgram: () => ({}),
      attachShader() {},
      linkProgram() {},
      deleteShader() {},
      getProgramParameter: () => true,
      useProgram() {},
      getUniformLocation: (_p: any, name: string) => name,
      createVertexArray: () => ({}),
      bindVertexArray() {},
      uniform1i() {},
      uniform1f(loc: string, a: number) {
        uniforms[loc] = [a]
      },
      uniform2f(loc: string, a: number, b: number) {
        uniforms[loc] = [a, b]
      },
      uniform4f(loc: string, a: number, b: number, c: number, d: number) {
        uniforms[loc] = [a, b, c, d]
      },
      enable() {},
      blendFunc() {},
      clearColor() {},
      clear() {},
      activeTexture() {},
      bindTexture() {},
      texParameteri() {},
      drawArrays() {},
      deleteProgram() {},
      deleteVertexArray() {},
      viewport() {
        stats.viewportCalls++
      },
      createTexture() {
        stats.createTexture++
        return { id: stats.createTexture }
      },
      deleteTexture() {
        stats.deleteTexture++
      },
      texImage2D(_t: number, _l: number, _if: number, w: number, h: number) {
        stats.texImage2DCalls.push({ w, h })
      },
      texSubImage2D(
        _t: number,
        _l: number,
        _x: number,
        _y: number,
        w: number,
        h: number,
        _f: number,
        _ty: number,
        src: any
      ) {
        stats.texSubImage2DCalls.push({ w, h, data: src })
      }
    }
    if (withUnpackPremul) {
      gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL = 0x9241
      gl.pixelStorei = (pname: number, val: any) => {
        if (pname === 0x9241 && val === true) stats.unpackPremulSet = true
      }
    }
    return { gl, stats, uniforms }
  }

  function comp(w: number, h: number, rgba = [200, 100, 50, 128]): SubtitleCompositionData {
    const data = new Uint8ClampedArray(w * h * 4)
    for (let i = 0; i < data.length; i += 4) {
      data[i] = rgba[0]
      data[i + 1] = rgba[1]
      data[i + 2] = rgba[2]
      data[i + 3] = rgba[3]
    }
    return { pixelData: new TestImageData(data, w, h) as unknown as ImageData, x: 10, y: 20 }
  }

  test('pools textures across size changes and 2<->1 oscillations, sets exact UV clamp bounds, and guards updateSize', async () => {
    installImageData()
    const { gl, stats, uniforms } = makeMockGl(true)
    let w = 0
    let h = 0
    let canvasResets = 0
    const canvas = {
      get width() {
        return w
      },
      set width(v: number) {
        w = v
        canvasResets++
      },
      get height() {
        return h
      },
      set height(v: number) {
        h = v
        canvasResets++
      },
      getContext: () => gl
    } as unknown as HTMLCanvasElement

    const renderer = new WebGL2Renderer()
    await renderer.setCanvas(canvas, 1920, 1080)
    expect(stats.unpackPremulSet).toBe(true)

    // Large 800x120 cue allocates pooled 1024x128 texture
    renderer.render([comp(800, 120), comp(400, 80)], 1920, 1080, 1, 1, 0, 0, 1)
    expect(stats.createTexture).toBe(2)
    expect(stats.deleteTexture).toBe(0)
    expect(stats.texImage2DCalls[0]).toEqual({ w: 1024, h: 128 })

    // Drop to 1 smaller cue (200x40): slot 0 reuses 1024x128, slot 1 is retained (no deleteTexture!)
    renderer.render([comp(200, 40)], 1920, 1080, 1, 1, 0, 0, 1)
    expect(stats.createTexture).toBe(2)
    expect(stats.deleteTexture).toBe(0)
    expect(uniforms.u_uvScale).toEqual([200 / 1024, 40 / 128])
    expect(uniforms.u_uvBounds).toEqual([0.5 / 1024, 0.5 / 128, 199.5 / 1024, 39.5 / 128])

    // Oscillate back to 2 cues: still 0 texture creations or deletions
    renderer.render([comp(600, 100), comp(300, 60)], 1920, 1080, 1, 1, 0, 0, 1)
    expect(stats.createTexture).toBe(2)
    expect(stats.deleteTexture).toBe(0)

    // Reclaim huge 4K texture when followed by tiny cue
    renderer.render([comp(3840, 2160)], 3840, 2160, 0.5, 0.5, 0, 0, 1)
    expect(stats.createTexture).toBe(3)
    expect(stats.deleteTexture).toBe(1)
    renderer.render([comp(200, 40)], 1920, 1080, 1, 1, 0, 0, 1)
    expect(stats.createTexture).toBe(4)
    expect(stats.deleteTexture).toBe(2)

    // No-op updateSize does not touch canvas or gl.viewport
    canvasResets = 0
    stats.viewportCalls = 0
    renderer.updateSize(1920, 1080)
    renderer.updateSize(1920, 1080)
    expect(canvasResets).toBe(0)
    expect(stats.viewportCalls).toBe(0)

    renderer.destroy()
  })

  test('fallback integer premultiplication matches Math.round(c * a / 255) accurately', async () => {
    installImageData()
    const { gl, stats } = makeMockGl(false)
    const canvas = { width: 16, height: 16, getContext: () => gl } as unknown as HTMLCanvasElement
    const renderer = new WebGL2Renderer()
    await renderer.setCanvas(canvas, 16, 16)

    // Build a 256x16 image testing many (c, a) combinations including 0, 1, 127, 128, 255
    const data = new Uint8ClampedArray(256 * 16 * 4)
    const alphas = [0, 1, 2, 15, 63, 64, 127, 128, 129, 191, 192, 200, 253, 254, 255, 77]
    for (let y = 0; y < 16; y++) {
      const a = alphas[y]
      for (let x = 0; x < 256; x++) {
        const idx = (y * 256 + x) * 4
        data[idx] = x
        data[idx + 1] = 255 - x
        data[idx + 2] = (x * 3) & 255
        data[idx + 3] = a
      }
    }

    renderer.render(
      [{ pixelData: new TestImageData(data, 256, 16) as unknown as ImageData, x: 0, y: 0 }],
      256,
      16,
      1,
      1,
      0,
      0,
      1
    )
    const uploaded = stats.texSubImage2DCalls[0].data as Uint8Array
    for (let i = 0; i < data.length; i += 4) {
      const a = data[i + 3]
      expect(uploaded[i]).toBe(Math.round((data[i] * a) / 255))
      expect(uploaded[i + 1]).toBe(Math.round((data[i + 1] * a) / 255))
      expect(uploaded[i + 2]).toBe(Math.round((data[i + 2] * a) / 255))
      expect(uploaded[i + 3]).toBe(a)
    }
    renderer.destroy()
  })

  test('handles 1x1 and exact-fit (capW === width) UV bounds, MAX_TEXTURE_SIZE cap, and context lost/restored', async () => {
    installImageData()
    const { gl, stats, uniforms } = makeMockGl(true)
    let lost = false
    gl.MAX_TEXTURE_SIZE = 0x0d33
    gl.getParameter = (p: number) => (p === 0x0d33 ? 2048 : 0)
    gl.isContextLost = () => lost

    const listeners = new Map<string, (e?: any) => void>()
    const canvas = {
      width: 64,
      height: 64,
      getContext: () => gl,
      addEventListener(type: string, fn: (e?: any) => void) {
        listeners.set(type, fn)
      },
      removeEventListener(type: string, fn: (e?: any) => void) {
        if (listeners.get(type) === fn) listeners.delete(type)
      }
    } as unknown as HTMLCanvasElement

    const renderer = new WebGL2Renderer()
    await renderer.setCanvas(canvas, 64, 64)

    // 1x1 single-pixel composition: minU === maxU === 0.5/64 (no NaN, no inversion)
    renderer.render([comp(1, 1)], 64, 64, 1, 1, 0, 0, 1)
    expect(uniforms.u_uvScale).toEqual([1 / 64, 1 / 64])
    expect(uniforms.u_uvBounds).toEqual([0.5 / 64, 0.5 / 64, 0.5 / 64, 0.5 / 64])

    // Exact-fit 64x64 (capW === width, capH === height)
    renderer.render([comp(64, 64)], 64, 64, 1, 1, 0, 0, 1)
    expect(uniforms.u_uvScale).toEqual([1, 1])
    expect(uniforms.u_uvBounds).toEqual([0.5 / 64, 0.5 / 64, 63.5 / 64, 63.5 / 64])

    // Context lost: prevents default, discards pooled handles, renders/clears become safe no-ops
    let prevented = false
    lost = true
    listeners.get('webglcontextlost')?.({ preventDefault: () => (prevented = true) })
    expect(prevented).toBe(true)
    const uploadsBeforeLost = stats.texSubImage2DCalls.length
    renderer.render([comp(16, 16)], 64, 64, 1, 1, 0, 0, 1)
    renderer.clear()
    renderer.updateSize(128, 128)
    expect(stats.texSubImage2DCalls.length).toBe(uploadsBeforeLost)

    // Context restored: re-initializes GL state and re-uploads textures cleanly
    lost = false
    const createsBeforeRestore = stats.createTexture
    listeners.get('webglcontextrestored')?.()
    renderer.render([comp(16, 16)], 64, 64, 1, 1, 0, 0, 1)
    expect(stats.createTexture).toBe(createsBeforeRestore + 1)
    expect(stats.texSubImage2DCalls.length).toBe(uploadsBeforeLost + 1)

    renderer.destroy()
    expect(listeners.size).toBe(0)
  })
})

describe('WebGPURenderer pooling, rgba8unorm, UV clamp, and upload fallback', () => {
  test('uses rgba8unorm, pools textures/bindGroups without 64x64 throwaway, and falls back cleanly when copyExternalImageToTexture throws', async () => {
    installImageData()
    ;(globalThis as any).GPUBufferUsage = { UNIFORM: 0x40, COPY_DST: 0x08, STORAGE: 0x80, MAP_READ: 0x01 }
    ;(globalThis as any).GPUTextureUsage = { TEXTURE_BINDING: 0x04, COPY_DST: 0x02, RENDER_ATTACHMENT: 0x10 }
    ;(globalThis as any).GPUShaderStage = { VERTEX: 0x01, FRAGMENT: 0x02 }

    const createdTextures: Array<{ size: number[]; format: string; usage: number }> = []
    const writtenQuads: Float32Array[] = []
    const writtenTextures: Uint8Array[] = []
    let createBG = 0
    let destroyTex = 0
    let copyExternalCalls = 0
    let failExternal = true

    const mockDevice: any = {
      createShaderModule: () => ({ getCompilationInfo: async () => ({ messages: [] }) }),
      createSampler: () => ({}),
      createBuffer: (desc: any) => ({ size: desc.size, destroy() {} }),
      createBindGroupLayout: () => ({}),
      createPipelineLayout: () => ({}),
      createRenderPipelineAsync: async () => ({}),
      createTexture: (desc: any) => {
        createdTextures.push({ size: desc.size, format: desc.format, usage: desc.usage })
        return {
          createView: () => ({}),
          destroy() {
            destroyTex++
          }
        }
      },
      createBindGroup: () => {
        createBG++
        return {}
      },
      createCommandEncoder: () => ({
        beginRenderPass: () => ({ setPipeline() {}, setBindGroup() {}, draw() {}, end() {} }),
        finish: () => ({})
      }),
      queue: {
        writeBuffer(_buf: any, _off: number, data: Float32Array) {
          if (data.length === 12) writtenQuads.push(new Float32Array(data))
        },
        copyExternalImageToTexture() {
          copyExternalCalls++
          if (failExternal) throw new TypeError('ImageData external copy unsupported')
        },
        writeTexture(_dst: any, data: Uint8Array) {
          writtenTextures.push(new Uint8Array(data))
        },
        submit() {}
      },
      destroy() {}
    }

    ;(globalThis as any).navigator = {
      gpu: {
        requestAdapter: async () => ({ requestDevice: async () => mockDevice }),
        getPreferredCanvasFormat: () => 'bgra8unorm'
      }
    }

    const canvas = {
      width: 1920,
      height: 1080,
      getContext: () => ({
        configure() {},
        getCurrentTexture: () => ({ width: 1920, height: 1080, createView: () => ({}) })
      })
    } as unknown as HTMLCanvasElement

    const renderer = new WebGPURenderer()
    await renderer.setCanvas(canvas, 1920, 1080)

    const c1Data = new Uint8ClampedArray(300 * 80 * 4)
    c1Data[0] = 200
    c1Data[1] = 100
    c1Data[2] = 50
    c1Data[3] = 255
    renderer.render(
      [{ pixelData: new TestImageData(c1Data, 300, 80) as unknown as ImageData, x: 10, y: 20 }],
      1920,
      1080,
      1,
      1,
      0,
      0,
      1
    )

    // No 64x64 throwaway texture; allocated directly at 512x128 with rgba8unorm
    expect(createdTextures.length).toBe(1)
    expect(createdTextures[0].size).toEqual([512, 128])
    expect(createdTextures[0].format).toBe('rgba8unorm')
    // copyExternalImageToTexture threw once and fell back to writeTexture with RGBA order preserved
    expect(copyExternalCalls).toBe(1)
    expect(writtenTextures.length).toBe(1)
    expect(Array.from(writtenTextures[0].subarray(0, 4))).toEqual([200, 100, 50, 255])

    // Second smaller cue (100x40): reuses pooled 512x128 texture & bind group, never retries copyExternalImageToTexture
    const c2Data = new Uint8ClampedArray(100 * 40 * 4)
    renderer.render(
      [{ pixelData: new TestImageData(c2Data, 100, 40) as unknown as ImageData, x: 5, y: 10 }],
      1920,
      1080,
      1,
      1,
      0,
      0,
      1
    )
    expect(createdTextures.length).toBe(1)
    expect(destroyTex).toBe(0)
    expect(createBG).toBe(1)
    expect(copyExternalCalls).toBe(1)

    // Verify UV scale and half-texel inset bounds in QuadData
    const q2 = writtenQuads[1]
    expect(q2[4]).toBeCloseTo(100 / 512, 6)
    expect(q2[5]).toBeCloseTo(40 / 128, 6)
    expect(q2[8]).toBeCloseTo(0.5 / 512, 6)
    expect(q2[9]).toBeCloseTo(0.5 / 128, 6)
    expect(q2[10]).toBeCloseTo(99.5 / 512, 6)
    expect(q2[11]).toBeCloseTo(39.5 / 128, 6)

    // Third cue in slot 1 after fallback omits RENDER_ATTACHMENT
    renderer.render(
      [
        { pixelData: new TestImageData(c2Data, 100, 40) as unknown as ImageData, x: 5, y: 10 },
        {
          pixelData: new TestImageData(new Uint8ClampedArray(80 * 40 * 4), 80, 40) as unknown as ImageData,
          x: 5,
          y: 60
        }
      ],
      1920,
      1080,
      1,
      1,
      0,
      0,
      1
    )
    expect(createdTextures[1].usage).toBe(0x04 | 0x02) // TEXTURE_BINDING | COPY_DST, no RENDER_ATTACHMENT

    renderer.destroy()
  })

  test('handles 1x1 & exact-fit UV bounds, non-sRGB ImageData fallback, and device.lost cleanup', async () => {
    installImageData()
    ;(globalThis as any).GPUBufferUsage = { UNIFORM: 0x40, COPY_DST: 0x08, STORAGE: 0x80, MAP_READ: 0x01 }
    ;(globalThis as any).GPUTextureUsage = { TEXTURE_BINDING: 0x04, COPY_DST: 0x02, RENDER_ATTACHMENT: 0x10 }
    ;(globalThis as any).GPUShaderStage = { VERTEX: 0x01, FRAGMENT: 0x02 }

    let resolveLost!: (info: any) => void
    const lostPromise = new Promise((r) => {
      resolveLost = r
    })
    const writtenQuads: Float32Array[] = []
    let copyExternalCalls = 0
    let writeTextureCalls = 0
    const createdTexSizes: number[][] = []

    const mockDevice: any = {
      limits: { maxTextureDimension2D: 2048 },
      lost: lostPromise,
      createShaderModule: () => ({ getCompilationInfo: async () => ({ messages: [] }) }),
      createSampler: () => ({}),
      createBuffer: () => ({ destroy() {} }),
      createBindGroupLayout: () => ({}),
      createPipelineLayout: () => ({}),
      createRenderPipelineAsync: async () => ({}),
      createTexture: (desc: any) => {
        createdTexSizes.push(desc.size)
        return { createView: () => ({}), destroy() {} }
      },
      createBindGroup: () => ({}),
      createCommandEncoder: () => ({
        beginRenderPass: () => ({ setPipeline() {}, setBindGroup() {}, draw() {}, end() {} }),
        finish: () => ({})
      }),
      queue: {
        writeBuffer(_b: any, _o: number, data: Float32Array) {
          if (data.length === 12) writtenQuads.push(new Float32Array(data))
        },
        copyExternalImageToTexture() {
          copyExternalCalls++
        },
        writeTexture() {
          writeTextureCalls++
        },
        submit() {}
      },
      destroy() {}
    }

    ;(globalThis as any).navigator = {
      gpu: {
        requestAdapter: async () => ({ requestDevice: async () => mockDevice }),
        getPreferredCanvasFormat: () => 'bgra8unorm'
      }
    }

    const canvas = {
      width: 64,
      height: 64,
      getContext: () => ({
        configure() {},
        getCurrentTexture: () => ({ width: 64, height: 64, createView: () => ({}) })
      })
    } as unknown as HTMLCanvasElement

    const renderer = new WebGPURenderer()
    await renderer.setCanvas(canvas, 64, 64)

    // 1x1 composition: minU === maxU === 0.5/64
    const img1x1 = new TestImageData(new Uint8ClampedArray([255, 0, 0, 255]), 1, 1) as unknown as ImageData
    renderer.render([{ pixelData: img1x1, x: 0, y: 0 }], 64, 64, 1, 1, 0, 0, 1)
    expect(writtenQuads[0][4]).toBeCloseTo(1 / 64, 6)
    expect(writtenQuads[0][8]).toBeCloseTo(0.5 / 64, 6)
    expect(writtenQuads[0][10]).toBeCloseTo(0.5 / 64, 6)
    expect(copyExternalCalls).toBe(1)

    // Exact-fit 64x64 composition
    const img64 = new TestImageData(new Uint8ClampedArray(64 * 64 * 4), 64, 64) as unknown as ImageData
    renderer.render([{ pixelData: img64, x: 0, y: 0 }], 64, 64, 1, 1, 0, 0, 1)
    expect(writtenQuads[1][4]).toBeCloseTo(1, 6)
    expect(writtenQuads[1][8]).toBeCloseTo(0.5 / 64, 6)
    expect(writtenQuads[1][10]).toBeCloseTo(63.5 / 64, 6)

    // Non-sRGB ImageData bypasses copyExternalImageToTexture and uses writeTexture cleanly
    const p3Img = Object.assign(new TestImageData(new Uint8ClampedArray(16 * 8 * 4), 16, 8), {
      colorSpace: 'display-p3'
    }) as unknown as ImageData
    renderer.render([{ pixelData: p3Img, x: 0, y: 0 }], 64, 64, 1, 1, 0, 0, 1)
    expect(copyExternalCalls).toBe(2)
    expect(writeTextureCalls).toBe(1)

    // Device lost resets all pooled resources and makes subsequent render() safe no-op
    resolveLost({ reason: 'destroyed', message: 'lost' })
    await Promise.resolve()
    await Promise.resolve()
    expect(renderer.initialized).toBe(false)
    expect(renderer.textures.length).toBe(0)
    expect(renderer.quadDataBuffers.length).toBe(0)
    expect(renderer.device).toBeNull()
    const writesAfterLoss = writeTextureCalls
    renderer.render([{ pixelData: img1x1, x: 0, y: 0 }], 64, 64, 1, 1, 0, 0, 1)
    expect(writeTextureCalls).toBe(writesAfterLoss)

    renderer.destroy()
  })
})

describe('Canvas2D dirty-rect clear, grow-only tempCanvas, and single-read updateCanvasSize', () => {
  test('moving cues leave zero ghost pixels while clearing only dirty bounds, and no-op resize skips work', async () => {
    installImageData()
    const canvasW = 200
    const canvasH = 100
    const framebuffer = new Uint8ClampedArray(canvasW * canvasH * 4)
    const clearCalls: Array<{ x: number; y: number; w: number; h: number }> = []
    const tempClears: Array<{ x: number; y: number; w: number; h: number }> = []
    let tempBacking = new Uint8ClampedArray(0)
    let tempW = 0
    let tempH = 0
    let tempResizes = 0
    let mainCanvasResets = 0
    let layoutReads = 0

    const mainCtx = {
      globalAlpha: 1,
      save() {},
      restore() {},
      clearRect(x: number, y: number, w: number, h: number) {
        clearCalls.push({ x, y, w, h })
        const x0 = Math.max(0, Math.floor(x))
        const y0 = Math.max(0, Math.floor(y))
        const x1 = Math.min(canvasW, Math.ceil(x + w))
        const y1 = Math.min(canvasH, Math.ceil(y + h))
        for (let py = y0; py < y1; py++) {
          for (let px = x0; px < x1; px++) {
            const idx = (py * canvasW + px) * 4
            framebuffer[idx] = 0
            framebuffer[idx + 1] = 0
            framebuffer[idx + 2] = 0
            framebuffer[idx + 3] = 0
          }
        }
      },
      drawImage(
        _src: any,
        sx: number,
        sy: number,
        sw: number,
        sh: number,
        dx: number,
        dy: number,
        dw: number,
        dh: number
      ) {
        // 1:1 software blit for verification
        for (let py = 0; py < dh; py++) {
          for (let px = 0; px < dw; px++) {
            const srcX = sx + Math.min(sw - 1, Math.floor((px * sw) / dw))
            const srcY = sy + Math.min(sh - 1, Math.floor((py * sh) / dh))
            const dstX = Math.floor(dx) + px
            const dstY = Math.floor(dy) + py
            if (dstX < 0 || dstY < 0 || dstX >= canvasW || dstY >= canvasH) continue
            const si = (srcY * tempW + srcX) * 4
            const di = (dstY * canvasW + dstX) * 4
            framebuffer[di] = tempBacking[si]
            framebuffer[di + 1] = tempBacking[si + 1]
            framebuffer[di + 2] = tempBacking[si + 2]
            framebuffer[di + 3] = tempBacking[si + 3]
          }
        }
      }
    }

    const tempCtx = {
      clearRect(x: number, y: number, w: number, h: number) {
        tempClears.push({ x, y, w, h })
      },
      putImageData(img: ImageData, ox: number, oy: number) {
        for (let py = 0; py < img.height; py++) {
          for (let px = 0; px < img.width; px++) {
            const si = (py * img.width + px) * 4
            const di = ((oy + py) * tempW + (ox + px)) * 4
            tempBacking[di] = img.data[si]
            tempBacking[di + 1] = img.data[si + 1]
            tempBacking[di + 2] = img.data[si + 2]
            tempBacking[di + 3] = img.data[si + 3]
          }
        }
      }
    }

    let createdCount = 0
    ;(globalThis as any).window = { devicePixelRatio: 1, getComputedStyle: () => ({ position: 'static' }) }
    ;(globalThis as any).document = {
      createElement: () => {
        const isMain = createdCount++ === 0
        if (isMain) {
          let cw = 0
          let ch = 0
          return {
            get width() {
              return cw
            },
            set width(v: number) {
              cw = v
              mainCanvasResets++
            },
            get height() {
              return ch
            },
            set height(v: number) {
              ch = v
              mainCanvasResets++
            },
            style: {},
            getContext: () => mainCtx
          }
        }
        return {
          get width() {
            return tempW
          },
          set width(v: number) {
            tempW = v
            tempResizes++
            tempBacking = new Uint8ClampedArray(tempW * Math.max(1, tempH) * 4)
          },
          get height() {
            return tempH
          },
          set height(v: number) {
            tempH = v
            tempResizes++
            tempBacking = new Uint8ClampedArray(Math.max(1, tempW) * tempH * 4)
          },
          style: {},
          getContext: () => tempCtx
        }
      }
    }
    ;(globalThis as any).ResizeObserver = class {
      observe() {}
      disconnect() {}
    }
    ;(globalThis as any).requestAnimationFrame = () => 1
    ;(globalThis as any).cancelAnimationFrame = () => {}

    const parent = {
      style: {},
      appendChild() {},
      removeChild() {},
      getBoundingClientRect: () => ({ x: 0, y: 0, left: 0, top: 0, width: canvasW, height: canvasH })
    }
    const video = {
      currentTime: 0,
      paused: true,
      ended: false,
      videoWidth: canvasW,
      videoHeight: canvasH,
      parentElement: parent,
      addEventListener() {},
      removeEventListener() {},
      getBoundingClientRect: () => {
        layoutReads++
        return { x: 0, y: 0, left: 0, top: 0, width: canvasW, height: canvasH }
      }
    } as unknown as HTMLVideoElement

    const fillFrame = (x: number, y: number, w: number, h: number, rgba: number[]): SubtitleData => {
      const d = new Uint8ClampedArray(w * h * 4)
      for (let i = 0; i < d.length; i += 4) {
        d[i] = rgba[0]
        d[i + 1] = rgba[1]
        d[i + 2] = rgba[2]
        d[i + 3] = rgba[3]
      }
      return {
        width: canvasW,
        height: canvasH,
        compositionData: [{ pixelData: new TestImageData(d, w, h) as unknown as ImageData, x, y }]
      }
    }

    class TestCanvasRenderer extends PgsRenderer {
      protected async init(): Promise<void> {
        this.createCanvas()
        this.isLoaded = true
        this.startRenderLoop()
      }
      protected findCurrentIndex(): number {
        return -1
      }
      protected renderAtIndex(): SubtitleData | undefined {
        return undefined
      }
    }

    const renderer = new TestCanvasRenderer({ video, backend: 'canvas2d', offscreenRender: false })
    await (renderer as any).initPromise

    // First cue at (10, 10) size 40x20 (green) -> initial render performs full canvas clear
    clearCalls.length = 0
    ;(renderer as any).renderFrameCanvas2D(fillFrame(10, 10, 40, 20, [0, 255, 0, 255]), 0)
    expect(clearCalls).toEqual([{ x: 0, y: 0, w: canvasW, h: canvasH }])

    // Second cue moves to (120, 60) size 30x15 (red) -> should clear ONLY dirty rect around (10,10,40,20) (+4px pad)
    clearCalls.length = 0
    ;(renderer as any).renderFrameCanvas2D(fillFrame(120, 60, 30, 15, [255, 0, 0, 255]), 1)
    expect(clearCalls).toEqual([{ x: 6, y: 6, w: 48, h: 28 }])

    // Verify ZERO ghost green pixels anywhere on the canvas and red cue is intact
    let nonZeroOutsideRed = 0
    for (let y = 0; y < canvasH; y++) {
      for (let x = 0; x < canvasW; x++) {
        const idx = (y * canvasW + x) * 4
        const insideRed = x >= 120 && x < 150 && y >= 60 && y < 75
        if (insideRed) {
          expect(framebuffer[idx]).toBe(255)
          expect(framebuffer[idx + 1]).toBe(0)
        } else if (framebuffer[idx + 3] !== 0) {
          nonZeroOutsideRed++
        }
      }
    }
    expect(nonZeroOutsideRed).toBe(0)
    // tempCanvas grew once on first cue and did NOT resize for smaller second cue
    expect(tempResizes).toBe(2)
    expect(tempClears.length).toBeGreaterThan(0)

    // Clear cue (index -1) clears only red cue's dirty rect, leaving empty canvas
    ;(renderer as any).renderFrameCanvas2D(undefined, -1)
    expect(framebuffer.every((b) => b === 0)).toBe(true)

    // No-op updateCanvasSize reads video layout once and does NOT reset canvas dimensions
    layoutReads = 0
    mainCanvasResets = 0
    ;(renderer as any).updateCanvasSize()
    ;(renderer as any).updateCanvasSize()
    expect(layoutReads).toBe(2)
    expect(mainCanvasResets).toBe(0)

    // Multi-composition cue -> single-composition cue (top comp disappears) + negative offset + displaySettings changes leave zero ghosts
    const multiFrame: SubtitleData = {
      width: canvasW,
      height: canvasH,
      compositionData: [
        fillFrame(0, 2, 30, 12, [0, 255, 0, 255]).compositionData[0],
        fillFrame(150, 80, 40, 16, [0, 0, 255, 255]).compositionData[0]
      ]
    }
    ;(renderer as any).renderFrameCanvas2D(multiFrame, 2)
    // Next cue drops comp 0 and keeps only comp 1 shifted with fractional scale/offset
    renderer.setDisplaySettings({ scale: 1.25, verticalOffset: -5, opacity: 0.75 })
    ;(renderer as any).renderFrameCanvas2D(fillFrame(100, 50, 20, 10, [255, 0, 0, 255]), 3)
    // Verify old top-left green comp region (0..35, 0..18) has ZERO ghost pixels
    for (let y = 0; y < 18; y++) {
      for (let x = 0; x < 35; x++) {
        const idx = (y * canvasW + x) * 4
        expect(framebuffer[idx + 3]).toBe(0)
      }
    }

    // Verify exact-fit tempCanvas (cw === tempW, ch === tempH) performs ZERO out-of-bounds clearRects
    tempClears.length = 0
    ;(renderer as any).renderFrameCanvas2D(fillFrame(0, 0, tempW, tempH, [255, 255, 255, 255]), 4)
    expect(tempClears.length).toBe(0)

    // Verify border clear rects never exceed [0..tempW] x [0..tempH]
    tempClears.length = 0
    ;(renderer as any).renderFrameCanvas2D(fillFrame(0, 0, tempW - 1, tempH - 1, [255, 255, 255, 255]), 5)
    for (const c of tempClears) {
      expect(c.x).toBeGreaterThanOrEqual(0)
      expect(c.y).toBeGreaterThanOrEqual(0)
      expect(c.x + c.w).toBeLessThanOrEqual(tempW)
      expect(c.y + c.h).toBeLessThanOrEqual(tempH)
    }

    // clearStreamPresentation leaves empty framebuffer
    ;(renderer as any).clearStreamPresentation()
    expect(framebuffer.every((b) => b === 0)).toBe(true)

    renderer.dispose()
  })
})

describe('React useBitSub in-place updates and subContent identity', () => {
  function createHookHarness<P, R>(hookFn: (props: P) => R) {
    const internals = (React as any).__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE
    const states: any[] = []
    const refs: { current: any }[] = []
    const effects: Array<{
      deps?: any[]
      create: () => (() => void) | void
      cleanup?: (() => void) | void
      pending: (() => (() => void) | void) | null
    }> = []
    let sIdx = 0
    let rIdx = 0
    let eIdx = 0
    const dispatcher = {
      useRef(initial: any) {
        const i = rIdx++
        if (i >= refs.length) refs.push({ current: initial })
        return refs[i]
      },
      useState(initial: any) {
        const i = sIdx++
        if (i >= states.length) states.push(typeof initial === 'function' ? initial() : initial)
        return [
          states[i],
          (val: any) => {
            states[i] = typeof val === 'function' ? val(states[i]) : val
          }
        ]
      },
      useEffect(create: () => (() => void) | void, deps?: any[]) {
        const i = eIdx++
        const prev = effects[i]
        let changed = !prev || !deps || !prev.deps || deps.length !== prev.deps.length
        if (!changed && deps && prev.deps) {
          for (let k = 0; k < deps.length; k++) {
            if (!Object.is(deps[k], prev.deps[k])) {
              changed = true
              break
            }
          }
        }
        if (changed) {
          effects[i] = { deps: deps ? [...deps] : undefined, create, cleanup: prev?.cleanup, pending: create }
        }
      }
    }
    return {
      render(props: P): R {
        sIdx = 0
        rIdx = 0
        eIdx = 0
        const prevH = internals.H
        internals.H = dispatcher
        let res!: R
        try {
          res = hookFn(props)
        } finally {
          internals.H = prevH
        }
        for (const eff of effects) {
          if (eff.pending) {
            if (typeof eff.cleanup === 'function') eff.cleanup()
            eff.cleanup = eff.pending()
            eff.pending = null
          }
        }
        return res
      },
      /** Simulate React 18/19 StrictMode dev double-invocation: run all cleanups, then re-run all setups keeping state/refs. */
      strictCycle() {
        for (const eff of effects) {
          if (typeof eff.cleanup === 'function') eff.cleanup()
          eff.cleanup = undefined
        }
        for (const eff of effects) {
          eff.cleanup = eff.create()
        }
      },
      unmount() {
        for (const eff of effects) {
          if (typeof eff.cleanup === 'function') eff.cleanup()
          eff.cleanup = undefined
        }
        effects.length = 0
      }
    }
  }

  test('updates displaySettings, timeOffset, cacheLimit, prefetchWindow, and debug in-place without recreating or refetching, and reloads when subContent reference changes', async () => {
    installImageData()
    const ctx2d = { clearRect() {}, save() {}, restore() {}, putImageData() {}, drawImage() {}, globalAlpha: 1 }
    ;(globalThis as any).Worker = undefined
    ;(globalThis as any).window = { devicePixelRatio: 1, getComputedStyle: () => ({ position: 'static' }) }
    ;(globalThis as any).document = {
      createElement: () => ({
        width: 1920,
        height: 1080,
        style: {},
        getContext: (k: string) => (k === '2d' ? ctx2d : null)
      })
    }
    ;(globalThis as any).ResizeObserver = class {
      observe() {}
      disconnect() {}
    }
    ;(globalThis as any).requestAnimationFrame = () => 1
    ;(globalThis as any).cancelAnimationFrame = () => {}

    // Minimal valid PGS header bytes so format detection picks 'pgs'
    const bufA = new Uint8Array([0x50, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0, 0]).buffer
    const bufB = new Uint8Array([0x50, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0, 0]).buffer

    let fetchCount = 0
    ;(globalThis as any).fetch = async () => {
      fetchCount++
      return new Response(bufA.slice(0), { status: 200 })
    }

    const video = {
      currentTime: 0,
      paused: true,
      ended: false,
      videoWidth: 1920,
      videoHeight: 1080,
      parentElement: { style: {}, appendChild() {}, removeChild() {} },
      addEventListener() {},
      removeEventListener() {},
      getBoundingClientRect: () => ({ x: 0, y: 0, left: 0, top: 0, width: 1920, height: 1080 })
    } as unknown as HTMLVideoElement
    const videoRef = { current: video }

    const harness = createHookHarness((opts: UseBitSubOptions) => useBitSub(videoRef, opts))
    const base: UseBitSubOptions = {
      subUrl: 'https://example.com/test.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      streamingLoad: false,
      rangeRequests: false,
      displaySettings: { opacity: 1.0 },
      timeOffset: 0,
      cacheLimit: 24,
      prefetchWindow: { before: 1, after: 2 },
      debug: false
    }
    harness.render(base)
    const initialController = harness.render(base).controller!
    const initialRenderer = initialController.renderer!
    await (initialRenderer as any).initPromise
    expect(fetchCount).toBe(1)

    // 10 slider/offset/cache/prefetch/debug mutations must NOT recreate renderer or refetch
    for (let i = 1; i <= 10; i++) {
      const nextOpts: UseBitSubOptions = {
        ...base,
        displaySettings: { opacity: 0.5 + i * 0.05, scale: 1 + i * 0.02 },
        timeOffset: i * 0.25,
        cacheLimit: 24 + i,
        prefetchWindow: { before: i, after: i + 1 },
        debug: i % 2 === 0
      }
      harness.render(nextOpts)
      const current = harness.render(nextOpts).controller!
      expect(current).toBe(initialController)
      expect(current.renderer).toBe(initialRenderer)
    }

    expect(fetchCount).toBe(1)
    expect(initialRenderer.getDisplaySettings().opacity).toBeCloseTo(1.0, 5)
    expect(initialRenderer.getDisplaySettings().scale).toBeCloseTo(1.2, 5)
    expect(initialRenderer.timeOffset).toBe(2.5)
    expect(initialRenderer.getCacheLimit()).toBe(34)

    // Now test subContent reference swap: switching from bufA -> bufB MUST recreate the renderer
    const optsA: UseBitSubOptions = {
      subContent: bufA,
      backend: 'canvas2d',
      offscreenRender: false,
      displaySettings: { opacity: 0.8 }
    }
    harness.render(optsA)
    const rendererA = harness.render(optsA).controller!.renderer!

    const optsB: UseBitSubOptions = {
      subContent: bufB,
      backend: 'canvas2d',
      offscreenRender: false,
      displaySettings: { opacity: 0.8 }
    }
    harness.render(optsB)
    const rendererB = harness.render(optsB).controller!.renderer!
    expect(rendererB).not.toBe(rendererA)

    // Toggle back to subUrl -> reloads cleanly
    const backToUrl: UseBitSubOptions = {
      subUrl: 'https://example.com/test.sup',
      backend: 'canvas2d',
      offscreenRender: false,
      streamingLoad: false,
      rangeRequests: false,
      displaySettings: { opacity: 0.6, scale: 1.5 }
    }
    harness.render(backToUrl)
    const rendererUrl2 = harness.render(backToUrl).controller!.renderer!
    expect(rendererUrl2).not.toBe(rendererB)

    // Updating displaySettings/timeOffset/cacheLimit BEFORE async init finishes must stick after init resolves
    const whileLoading: UseBitSubOptions = {
      ...backToUrl,
      displaySettings: { opacity: 0.4 }, // also removes controlled `scale: 1.5` -> should reset scale to 1.0!
      timeOffset: 1.75,
      cacheLimit: 42
    }
    harness.render(whileLoading)
    await (rendererUrl2 as any).initPromise
    expect(rendererUrl2.getDisplaySettings().opacity).toBeCloseTo(0.4, 5)
    expect(rendererUrl2.getDisplaySettings().scale).toBeCloseTo(1.0, 5)
    expect(rendererUrl2.timeOffset).toBe(1.75)
    expect(rendererUrl2.getCacheLimit()).toBe(42)

    // Removing displaySettings prop completely resets display settings to defaults
    const removedDs: UseBitSubOptions = {
      ...backToUrl,
      displaySettings: undefined,
      timeOffset: undefined,
      cacheLimit: undefined
    }
    harness.render(removedDs)
    expect(rendererUrl2.getDisplaySettings().opacity).toBeCloseTo(1.0, 5)
    expect(rendererUrl2.timeOffset).toBe(0)
    expect(rendererUrl2.getCacheLimit()).toBe(24)

    // StrictMode double-mount/unmount simulation: unmount disposes cleanly and fresh mount works with latest options
    harness.unmount()
    expect((rendererUrl2 as any).disposed).toBe(true)

    const strictHarness = createHookHarness((opts: UseBitSubOptions) => useBitSub(videoRef, opts))
    const strictOpts: UseBitSubOptions = {
      subContent: bufA,
      backend: 'canvas2d',
      offscreenRender: false,
      displaySettings: { opacity: 0.7 },
      timeOffset: 0.5,
      cacheLimit: 12
    }
    // StrictMode double-mount/unmount simulation (React 18/19): cleanup + immediate setup preserving refs/state
    strictHarness.render(strictOpts)
    const firstCtrl = strictHarness.render(strictOpts).controller!
    strictHarness.strictCycle()
    expect(firstCtrl.disposed).toBe(true)
    const secondCtrl = strictHarness.render(strictOpts).controller!
    expect(secondCtrl).not.toBe(firstCtrl)
    expect(secondCtrl.disposed).toBe(false)
    expect(secondCtrl.renderer!.getDisplaySettings().opacity).toBeCloseTo(0.7, 5)
    expect(secondCtrl.renderer!.timeOffset).toBe(0.5)
    expect(secondCtrl.renderer!.getCacheLimit()).toBe(12)
    strictHarness.unmount()
    expect(secondCtrl.disposed).toBe(true)
  })
})

describe('frame-export renderFrameData fast-path bit-exact parity', () => {
  function refBlend(frame: SubtitleData, crop: 'bounds' | 'screen'): Uint8ClampedArray {
    let minX = Infinity
    let minY = Infinity
    let maxX = -Infinity
    let maxY = -Infinity
    for (const c of frame.compositionData) {
      minX = Math.min(minX, c.x)
      minY = Math.min(minY, c.y)
      maxX = Math.max(maxX, c.x + c.pixelData.width)
      maxY = Math.max(maxY, c.y + c.pixelData.height)
    }
    const ox = crop === 'screen' ? 0 : minX
    const oy = crop === 'screen' ? 0 : minY
    const tw = crop === 'screen' ? frame.width : maxX - minX
    const th = crop === 'screen' ? frame.height : maxY - minY
    const out = new Uint8ClampedArray(tw * th * 4)
    for (const c of frame.compositionData) {
      const src = c.pixelData.data
      const sw = c.pixelData.width
      const sh = c.pixelData.height
      const dx = c.x - ox
      const dy = c.y - oy
      for (let y = Math.max(0, dy); y < Math.min(th, dy + sh); y++) {
        for (let x = Math.max(0, dx); x < Math.min(tw, dx + sw); x++) {
          const si = ((y - dy) * sw + (x - dx)) * 4
          const di = (y * tw + x) * 4
          const sa = src[si + 3]
          if (sa === 0) continue
          if (sa === 255) {
            out[di] = src[si]
            out[di + 1] = src[si + 1]
            out[di + 2] = src[si + 2]
            out[di + 3] = 255
            continue
          }
          const da = out[di + 3]
          if (da === 0) {
            out[di] = src[si]
            out[di + 1] = src[si + 1]
            out[di + 2] = src[si + 2]
            out[di + 3] = sa
            continue
          }
          const saN = sa / 255
          const daN = da / 255
          const outA = saN + daN * (1 - saN)
          out[di] = Math.round((src[si] * saN + out[di] * daN * (1 - saN)) / outA)
          out[di + 1] = Math.round((src[si + 1] * saN + out[di + 1] * daN * (1 - saN)) / outA)
          out[di + 2] = Math.round((src[si + 2] * saN + out[di + 2] * daN * (1 - saN)) / outA)
          out[di + 3] = Math.round(outA * 255)
        }
      }
    }
    return out
  }

  test('matches Porter-Duff source-over with 0 channel delta for single, disjoint, overlapping, and dirty-RGB inputs', () => {
    installImageData()
    const makeMixed = (w: number, h: number, seed: number): ImageData => {
      const data = new Uint8ClampedArray(w * h * 4)
      for (let i = 0; i < data.length; i += 4) {
        const p = (i >> 2) + seed
        const mode = p % 5
        data[i] = (p * 17) & 255
        data[i + 1] = (p * 31) & 255
        data[i + 2] = (p * 47) & 255
        // Include dirty-RGB alpha=0, alpha=255, and varied semi-transparent alphas
        data[i + 3] = mode === 0 ? 0 : mode === 1 ? 255 : ((p * 29) % 254) + 1
      }
      return new TestImageData(data, w, h) as unknown as ImageData
    }

    const frame: SubtitleData = {
      width: 64,
      height: 48,
      compositionData: [
        { pixelData: makeMixed(24, 16, 1), x: 4, y: 6 },
        { pixelData: makeMixed(20, 14, 7), x: 14, y: 12 }, // overlapping comp 1
        { pixelData: makeMixed(12, 10, 19), x: 46, y: 30 } // disjoint from comp 1 & 2
      ]
    }

    for (const crop of ['bounds', 'screen'] as const) {
      const expected = refBlend(frame, crop)
      const actual = renderFrameData(frame, { crop })!
      let maxDelta = 0
      for (let i = 0; i < expected.length; i++) {
        maxDelta = Math.max(maxDelta, Math.abs(expected[i] - actual.imageData.data[i]))
      }
      expect(maxDelta).toBe(0)
    }
  })
})
