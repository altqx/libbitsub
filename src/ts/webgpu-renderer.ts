/// <reference types="@webgpu/types" />

import type { SubtitleCompositionData } from './types'

// WGSL Vertex Shader
const VERTEX_SHADER = /* wgsl */ `
struct VertexOutput {
  @builtin(position) position: vec4f,
  @location(0) texCoord: vec2f,
}

struct Uniforms {
  resolution: vec2f,
  opacity: f32,
}

struct QuadData {
  destRect: vec4f,   // x, y, w, h in pixels
  uvScale: vec4f,    // activeW / capW, activeH / capH, 0, 0
  uvBounds: vec4f,   // minU, minV, maxU, maxV
}

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var<storage, read> quadData: QuadData;

// Quad vertices (two triangles)
const QUAD_POSITIONS = array<vec2f, 6>(
  vec2f(0.0, 0.0),
  vec2f(1.0, 0.0),
  vec2f(0.0, 1.0),
  vec2f(1.0, 0.0),
  vec2f(1.0, 1.0),
  vec2f(0.0, 1.0)
);

@vertex
fn vertexMain(@builtin(vertex_index) vertexIndex: u32) -> VertexOutput {
  var output: VertexOutput;

  let quadPos = QUAD_POSITIONS[vertexIndex];
  let wh = quadData.destRect.zw;

  // Calculate pixel position
  let pixelPos = quadData.destRect.xy + quadPos * wh;

  // Convert to clip space (-1 to 1)
  var clipPos = (pixelPos / uniforms.resolution) * 2.0 - 1.0;
  clipPos.y = -clipPos.y;  // Flip Y for canvas coordinates

  output.position = vec4f(clipPos, 0.0, 1.0);
  output.texCoord = quadPos * quadData.uvScale.xy;

  return output;
}
`

// WGSL Fragment Shader - sample RGBA texture clamped to active sub-rect
const FRAGMENT_SHADER = /* wgsl */ `
struct Uniforms {
  resolution: vec2f,
  opacity: f32,
}

struct QuadData {
  destRect: vec4f,
  uvScale: vec4f,
  uvBounds: vec4f,
}

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var<storage, read> quadData: QuadData;
@group(0) @binding(2) var texSampler: sampler;
@group(0) @binding(3) var tex: texture_2d<f32>;

struct FragmentInput {
  @location(0) texCoord: vec2f,
}

@fragment
fn fragmentMain(input: FragmentInput) -> @location(0) vec4f {
  // Clamp to active sub-rect texel centers so linear filtering never bleeds stale texels.
  let uv = clamp(input.texCoord, quadData.uvBounds.xy, quadData.uvBounds.zw);
  return textureSample(tex, texSampler, uv) * uniforms.opacity;
}
`

const MAX_POOLED_SLOTS = 8
const SHRINK_MIN_PIXELS = 1024 * 1024 // 4 MiB RGBA threshold before reclaiming oversized pooled textures
const SUBTITLE_TEXTURE_FORMAT: GPUTextureFormat = 'rgba8unorm'
const IS_LITTLE_ENDIAN = new Uint8Array(new Uint32Array([0x01020304]).buffer)[0] === 0x04

function nextPooledDim(needed: number, maxDim = Number.POSITIVE_INFINITY): number {
  let target: number
  if (needed <= 64) target = 64
  else if (needed <= 2048) {
    let dim = 64
    while (dim < needed) dim <<= 1
    target = dim
  } else {
    target = (needed + 63) & ~63
  }
  return maxDim > 0 && Number.isFinite(maxDim) ? Math.max(needed, Math.min(maxDim, target)) : target
}

function premultiplyRgbaInto(src: Uint8ClampedArray, dst: Uint8Array): void {
  const len = src.length
  if (IS_LITTLE_ENDIAN && (src.byteOffset & 3) === 0 && (dst.byteOffset & 3) === 0) {
    const pixelCount = len >>> 2
    const src32 = new Uint32Array(src.buffer, src.byteOffset, pixelCount)
    const dst32 = new Uint32Array(dst.buffer, dst.byteOffset, pixelCount)
    for (let i = 0; i < pixelCount; i++) {
      const px = src32[i]
      const a = px >>> 24
      if (a === 255) {
        dst32[i] = px
      } else if (a === 0) {
        dst32[i] = 0
      } else {
        const r = (px & 0xff) * a + 128
        const g = ((px >>> 8) & 0xff) * a + 128
        const b = ((px >>> 16) & 0xff) * a + 128
        const pr = (r + (r >>> 8)) >>> 8
        const pg = (g + (g >>> 8)) >>> 8
        const pb = (b + (b >>> 8)) >>> 8
        dst32[i] = (pr | (pg << 8) | (pb << 16) | (a << 24)) >>> 0
      }
    }
    return
  }

  for (let j = 0; j < len; j += 4) {
    const a = src[j + 3]
    if (a === 255) {
      dst[j] = src[j]
      dst[j + 1] = src[j + 1]
      dst[j + 2] = src[j + 2]
      dst[j + 3] = 255
    } else if (a === 0) {
      dst[j] = 0
      dst[j + 1] = 0
      dst[j + 2] = 0
      dst[j + 3] = 0
    } else {
      const r = src[j] * a + 128
      const g = src[j + 1] * a + 128
      const b = src[j + 2] * a + 128
      dst[j] = (r + (r >>> 8)) >>> 8
      dst[j + 1] = (g + (g >>> 8)) >>> 8
      dst[j + 2] = (b + (b >>> 8)) >>> 8
      dst[j + 3] = a
    }
  }
}

interface TextureInfo {
  texture: GPUTexture
  view: GPUTextureView
  capacityWidth: number
  capacityHeight: number
  hasRenderAttachment: boolean
  width: number
  height: number
  /** Reference to the last uploaded source pixel data – used to skip redundant upload. */
  sourceData: Uint8ClampedArray | null
  /** Cached bind group – valid as long as texture view and quad buffer haven't changed. */
  bindGroup: GPUBindGroup | null
}

/**
 * Check if WebGPU is supported in the current browser.
 */
export function isWebGPUSupported(): boolean {
  return typeof navigator !== 'undefined' && 'gpu' in navigator
}

/**
 * WebGPU-based subtitle renderer.
 * Uploads RGBA bitmap data to GPU textures and renders textured quads.
 */
export class WebGPURenderer {
  device: GPUDevice | null = null
  context: GPUCanvasContext | null = null
  pipeline: GPURenderPipeline | null = null
  sampler: GPUSampler | null = null
  bindGroupLayout: GPUBindGroupLayout | null = null

  // Uniform buffer for resolution
  uniformBuffer: GPUBuffer | null = null

  // Quad data buffers (one per pooled composition slot)
  quadDataBuffers: (GPUBuffer | undefined)[] = []

  // Textures for compositions (pooled by slot)
  textures: (TextureInfo | undefined)[] = []
  pendingDestroyTextures: GPUTexture[] = []

  format: GPUTextureFormat = 'bgra8unorm'

  // Preallocated scratch buffers (zero per-frame JS TypedArray allocations)
  private readonly uniformScratch = new Float32Array(4)
  private readonly quadDataScratch = new Float32Array(12)
  private premulScratch: Uint8Array | null = null
  private _copyExternalImageSupported = false
  private _maxTextureDimension2D = Number.POSITIVE_INFINITY

  private _canvas: HTMLCanvasElement | null = null
  private _initPromise: Promise<void> | null = null
  private _initialized = false
  private _lastCanvasWidth = 0
  private _lastCanvasHeight = 0

  /**
   * Initialize the WebGPU renderer.
   * Returns a promise that resolves when initialization is complete.
   */
  async init(): Promise<void> {
    if (this._initPromise) return this._initPromise
    this._initPromise = this._initDevice()
    return this._initPromise
  }

  private async assertShaderModuleValid(module: GPUShaderModule, label: string): Promise<void> {
    const info = await module.getCompilationInfo()
    const errors = info.messages.filter((message) => message.type === 'error')

    if (errors.length === 0) return

    const formatted = errors
      .map((message) => {
        const line = message.lineNum > 0 ? `:${message.lineNum}:${message.linePos}` : ''
        return `${label}${line} ${message.message}`
      })
      .join('\n')

    throw new Error(`WebGPU ${label} shader compilation failed:\n${formatted}`)
  }

  private async _initDevice(): Promise<void> {
    if (!navigator.gpu) {
      throw new Error('WebGPU not supported')
    }

    const adapter = await navigator.gpu.requestAdapter({
      powerPreference: 'high-performance'
    })

    if (!adapter) {
      throw new Error('No WebGPU adapter found')
    }

    const device = await adapter.requestDevice()
    this.device = device
    this.format = navigator.gpu.getPreferredCanvasFormat()
    this._copyExternalImageSupported = typeof device.queue?.copyExternalImageToTexture === 'function'
    const maxDim = device.limits?.maxTextureDimension2D
    this._maxTextureDimension2D =
      typeof maxDim === 'number' && Number.isFinite(maxDim) && maxDim > 0 ? maxDim : Number.POSITIVE_INFINITY

    if (device.lost && typeof device.lost.then === 'function') {
      void device.lost.then(() => {
        if (this.device !== device) return
        this._resetDeviceResources()
      })
    }

    // Create shader modules
    const vertexModule = this.device.createShaderModule({
      code: VERTEX_SHADER
    })

    const fragmentModule = this.device.createShaderModule({
      code: FRAGMENT_SHADER
    })

    await this.assertShaderModuleValid(vertexModule, 'vertex')
    await this.assertShaderModuleValid(fragmentModule, 'fragment')

    // Create sampler - use linear filtering for smooth scaling
    this.sampler = this.device.createSampler({
      magFilter: 'linear',
      minFilter: 'linear',
      addressModeU: 'clamp-to-edge',
      addressModeV: 'clamp-to-edge'
    })

    // Create uniform buffer
    this.uniformBuffer = this.device.createBuffer({
      size: 16,
      usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST
    })

    // Create bind group layout
    this.bindGroupLayout = this.device.createBindGroupLayout({
      entries: [
        {
          binding: 0,
          visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT,
          buffer: { type: 'uniform' }
        },
        {
          binding: 1,
          visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT,
          buffer: { type: 'read-only-storage' }
        },
        {
          binding: 2,
          visibility: GPUShaderStage.FRAGMENT,
          sampler: { type: 'filtering' }
        },
        {
          binding: 3,
          visibility: GPUShaderStage.FRAGMENT,
          texture: { sampleType: 'float' }
        }
      ]
    })

    // Create pipeline layout
    const pipelineLayout = this.device.createPipelineLayout({
      bindGroupLayouts: [this.bindGroupLayout]
    })

    // Create render pipeline with alpha blending
    this.pipeline = await this.device.createRenderPipelineAsync({
      layout: pipelineLayout,
      vertex: {
        module: vertexModule,
        entryPoint: 'vertexMain'
      },
      fragment: {
        module: fragmentModule,
        entryPoint: 'fragmentMain',
        targets: [
          {
            format: this.format,
            blend: {
              color: {
                srcFactor: 'one',
                dstFactor: 'one-minus-src-alpha',
                operation: 'add'
              },
              alpha: {
                srcFactor: 'one',
                dstFactor: 'one-minus-src-alpha',
                operation: 'add'
              }
            }
          }
        ]
      },
      primitive: {
        topology: 'triangle-list'
      }
    })

    this._initialized = true
  }

  /**
   * Configure the canvas for WebGPU rendering.
   */
  async setCanvas(canvas: HTMLCanvasElement, width: number, height: number): Promise<void> {
    await this.init()

    if (!this.device) {
      throw new Error('WebGPU device not initialized')
    }
    if (width <= 0 || height <= 0) {
      return
    }

    this._canvas = canvas

    // Update canvas size before configuring to keep the swap chain in sync.
    canvas.width = width
    canvas.height = height
    this._lastCanvasWidth = width
    this._lastCanvasHeight = height

    // Get WebGPU context
    if (!this.context) {
      this.context = canvas.getContext('webgpu')
      if (!this.context) {
        throw new Error('Could not get WebGPU context')
      }

      this.context.configure({
        device: this.device,
        format: this.format,
        alphaMode: 'premultiplied'
      })
    }

    // Update uniform buffer with resolution
    this.uniformScratch[0] = width
    this.uniformScratch[1] = height
    this.uniformScratch[2] = 1
    this.uniformScratch[3] = 0
    this.device.queue.writeBuffer(this.uniformBuffer!, 0, this.uniformScratch)
  }

  /**
   * Update canvas dimensions.
   */
  updateSize(width: number, height: number): void {
    if (!this.device || !this._canvas || width <= 0 || height <= 0) return
    if (width === this._lastCanvasWidth && height === this._lastCanvasHeight) return

    this._canvas.width = width
    this._canvas.height = height
    this._lastCanvasWidth = width
    this._lastCanvasHeight = height

    this.uniformScratch[0] = width
    this.uniformScratch[1] = height
    this.uniformScratch[2] = 1
    this.uniformScratch[3] = 0
    this.device.queue.writeBuffer(this.uniformBuffer!, 0, this.uniformScratch)
  }

  private createTextureInfo(capacityWidth: number, capacityHeight: number, forCopyExternalImage: boolean): TextureInfo {
    // copyExternalImageToTexture requires RENDER_ATTACHMENT in the WebGPU spec;
    // writeTexture-only sampled textures omit RENDER_ATTACHMENT.
    const usage = forCopyExternalImage
      ? GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.RENDER_ATTACHMENT
      : GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST

    const texture = this.device!.createTexture({
      size: [capacityWidth, capacityHeight],
      format: SUBTITLE_TEXTURE_FORMAT,
      usage
    })

    return {
      texture,
      view: texture.createView(),
      capacityWidth,
      capacityHeight,
      hasRenderAttachment: forCopyExternalImage,
      width: 0,
      height: 0,
      sourceData: null,
      bindGroup: null
    }
  }

  private ensureTexture(index: number, width: number, height: number, wantCopyExternalImage: boolean): TextureInfo {
    const existing = this.textures[index]
    let shrink = false

    if (existing) {
      const fits =
        existing.capacityWidth >= width &&
        existing.capacityHeight >= height &&
        (!wantCopyExternalImage || existing.hasRenderAttachment)
      const existingPixels = existing.capacityWidth * existing.capacityHeight
      const neededPixels = width * height
      shrink = existingPixels > SHRINK_MIN_PIXELS && existingPixels > neededPixels * 4
      if (fits && !shrink) {
        return existing
      }
      this.pendingDestroyTextures.push(existing.texture)
    }

    // Grow monotonically on both axes so width/height fluctuations don't thrash reallocation.
    const targetW = nextPooledDim(width, this._maxTextureDimension2D)
    const targetH = nextPooledDim(height, this._maxTextureDimension2D)
    const capacityWidth = existing && !shrink ? Math.max(existing.capacityWidth, targetW) : targetW
    const capacityHeight = existing && !shrink ? Math.max(existing.capacityHeight, targetH) : targetH

    const next = this.createTextureInfo(capacityWidth, capacityHeight, wantCopyExternalImage)
    this.textures[index] = next
    return next
  }

  private ensureQuadBuffer(index: number): GPUBuffer {
    let buffer = this.quadDataBuffers[index]
    if (!buffer) {
      buffer = this.device!.createBuffer({
        size: 48, // 3 x vec4f (destRect, uvScale, uvBounds)
        usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST
      })
      this.quadDataBuffers[index] = buffer
    }
    return buffer
  }

  private getPremulScratch(byteLength: number): Uint8Array {
    if (!this.premulScratch || this.premulScratch.byteLength < byteLength) {
      this.premulScratch = new Uint8Array(byteLength)
    }
    return this.premulScratch.byteLength === byteLength
      ? this.premulScratch
      : this.premulScratch.subarray(0, byteLength)
  }

  /**
   * Render subtitle compositions to the canvas.
   */
  render(
    compositions: SubtitleCompositionData[],
    screenWidth: number,
    screenHeight: number,
    scaleX: number,
    scaleY: number,
    shiftX: number,
    shiftY: number,
    opacity: number
  ): void {
    if (!this.device || !this.context || !this.pipeline || !this._canvas) return

    let textureView: GPUTextureView
    try {
      const currentTexture = this.context.getCurrentTexture()
      if (currentTexture.width === 0 || currentTexture.height === 0) return
      textureView = currentTexture.createView()
    } catch {
      return
    }

    this.uniformScratch[0] = this._canvas.width
    this.uniformScratch[1] = this._canvas.height
    this.uniformScratch[2] = opacity
    this.uniformScratch[3] = 0
    this.device.queue.writeBuffer(this.uniformBuffer!, 0, this.uniformScratch)

    const commandEncoder = this.device.createCommandEncoder()

    // Begin render pass with clear
    const renderPass = commandEncoder.beginRenderPass({
      colorAttachments: [
        {
          view: textureView,
          clearValue: { r: 0, g: 0, b: 0, a: 0 },
          loadOp: 'clear',
          storeOp: 'store'
        }
      ]
    })

    renderPass.setPipeline(this.pipeline)

    // Render each composition
    for (let i = 0; i < compositions.length; i++) {
      const comp = compositions[i]
      const { pixelData, x, y } = comp
      const { width, height, data } = pixelData

      if (width <= 0 || height <= 0) continue

      const colorSpace = (pixelData as { colorSpace?: string }).colorSpace
      const isSrgbImageData = !colorSpace || colorSpace === 'srgb'
      const canCopyExternal =
        this._copyExternalImageSupported &&
        isSrgbImageData &&
        typeof ImageData !== 'undefined' &&
        pixelData instanceof ImageData

      const texInfo = this.ensureTexture(i, width, height, canCopyExternal)
      const quadBuffer = this.ensureQuadBuffer(i)

      // Only upload when the source ImageData buffer or dimensions changed
      if (texInfo.sourceData !== data || texInfo.width !== width || texInfo.height !== height) {
        let uploadedViaExternal = false
        if (canCopyExternal) {
          try {
            this.device.queue.copyExternalImageToTexture(
              { source: pixelData },
              { texture: texInfo.texture, premultipliedAlpha: true },
              { width, height }
            )
            uploadedViaExternal = true
          } catch {
            // Browser does not support ImageData in copyExternalImageToTexture; fall back permanently.
            this._copyExternalImageSupported = false
          }
        }

        if (!uploadedViaExternal) {
          const uploadData = this.getPremulScratch(data.length)
          premultiplyRgbaInto(data, uploadData)
          this.device.queue.writeTexture(
            { texture: texInfo.texture },
            uploadData as Uint8Array<ArrayBuffer>,
            { bytesPerRow: width * 4 },
            { width, height }
          )
        }

        texInfo.sourceData = data
        texInfo.width = width
        texInfo.height = height
      }

      // Calculate scaled position and size
      const scaledWidth = width * scaleX
      const scaledHeight = height * scaleY
      const adjustedX = x * scaleX + shiftX
      const adjustedY = y * scaleY + shiftY

      const invCapW = 1 / texInfo.capacityWidth
      const invCapH = 1 / texInfo.capacityHeight
      const minU = 0.5 * invCapW
      const minV = 0.5 * invCapH
      const maxU = Math.max(minU, (width - 0.5) * invCapW)
      const maxV = Math.max(minV, (height - 0.5) * invCapH)

      // Update quad data buffer using reusable scratch array
      const quadData = this.quadDataScratch
      quadData[0] = adjustedX
      quadData[1] = adjustedY
      quadData[2] = scaledWidth
      quadData[3] = scaledHeight
      quadData[4] = width * invCapW
      quadData[5] = height * invCapH
      quadData[6] = 0
      quadData[7] = 0
      quadData[8] = minU
      quadData[9] = minV
      quadData[10] = maxU
      quadData[11] = maxV

      this.device.queue.writeBuffer(quadBuffer, 0, quadData)

      // Reuse cached bind group; only invalidated when the pooled texture is reallocated
      if (!texInfo.bindGroup) {
        texInfo.bindGroup = this.device.createBindGroup({
          layout: this.bindGroupLayout!,
          entries: [
            { binding: 0, resource: { buffer: this.uniformBuffer! } },
            { binding: 1, resource: { buffer: quadBuffer } },
            { binding: 2, resource: this.sampler! },
            { binding: 3, resource: texInfo.view }
          ]
        })
      }

      renderPass.setBindGroup(0, texInfo.bindGroup)
      renderPass.draw(6) // 6 vertices for quad
    }

    renderPass.end()
    this.device.queue.submit([commandEncoder.finish()])

    // Destroy old textures after submit
    for (const tex of this.pendingDestroyTextures) {
      tex.destroy()
    }
    this.pendingDestroyTextures = []

    // Retain up to MAX_POOLED_SLOTS textures/buffers across 2<->1 composition oscillations
    const keepSlots = Math.max(compositions.length, MAX_POOLED_SLOTS)
    if (this.textures.length > keepSlots) {
      for (let i = keepSlots; i < this.textures.length; i++) {
        this.textures[i]?.texture.destroy()
      }
      this.textures.length = keepSlots
    }
    if (this.quadDataBuffers.length > keepSlots) {
      for (let i = keepSlots; i < this.quadDataBuffers.length; i++) {
        this.quadDataBuffers[i]?.destroy()
      }
      this.quadDataBuffers.length = keepSlots
    }
  }

  /**
   * Clear the canvas.
   */
  clear(): void {
    if (!this.device || !this.context) return

    try {
      const currentTexture = this.context.getCurrentTexture()
      if (currentTexture.width === 0 || currentTexture.height === 0) return

      const commandEncoder = this.device.createCommandEncoder()
      const renderPass = commandEncoder.beginRenderPass({
        colorAttachments: [
          {
            view: currentTexture.createView(),
            clearValue: { r: 0, g: 0, b: 0, a: 0 },
            loadOp: 'clear',
            storeOp: 'store'
          }
        ]
      })

      renderPass.end()
      this.device.queue.submit([commandEncoder.finish()])
    } catch {
      return
    }
  }

  /**
   * Read back the current swap-chain texture as straight (non-premultiplied) RGBA.
   * Intended for visual-regression / golden-image tests.
   */
  async readPixels(): Promise<{ data: Uint8ClampedArray; width: number; height: number }> {
    if (!this.device || !this.context || !this._canvas) {
      return { data: new Uint8ClampedArray(0), width: 0, height: 0 }
    }

    const width = this._canvas.width
    const height = this._canvas.height
    if (width <= 0 || height <= 0) {
      return { data: new Uint8ClampedArray(0), width: 0, height: 0 }
    }

    const bytesPerRow = Math.ceil((width * 4) / 256) * 256
    const bufferSize = bytesPerRow * height
    const readBuffer = this.device.createBuffer({
      size: bufferSize,
      usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ
    })

    try {
      // Must copy in the same turn as the draw; awaiting first would present the swapchain.
      const sourceTexture = this.context.getCurrentTexture()
      const encoder = this.device.createCommandEncoder()
      encoder.copyTextureToBuffer({ texture: sourceTexture }, { buffer: readBuffer, bytesPerRow }, { width, height })
      this.device.queue.submit([encoder.finish()])
      // mapAsync is safe after the copy has been encoded/submitted.
      await readBuffer.mapAsync(GPUMapMode.READ)

      const packed = new Uint8Array(readBuffer.getMappedRange())
      const data = new Uint8ClampedArray(width * height * 4)
      const isBgra = this.format === 'bgra8unorm'

      for (let y = 0; y < height; y += 1) {
        const srcRow = y * bytesPerRow
        for (let x = 0; x < width; x += 1) {
          const src = srcRow + x * 4
          const dst = (y * width + x) * 4
          let r = packed[src]!
          let g = packed[src + 1]!
          let b = packed[src + 2]!
          const a = packed[src + 3]!
          if (isBgra) {
            const tmp = r
            r = b
            b = tmp
          }
          if (a > 0 && a < 255) {
            const inv = 255 / a
            r = Math.min(255, Math.round(r * inv))
            g = Math.min(255, Math.round(g * inv))
            b = Math.min(255, Math.round(b * inv))
          }
          data[dst] = r
          data[dst + 1] = g
          data[dst + 2] = b
          data[dst + 3] = a
        }
      }

      return { data, width, height }
    } finally {
      try {
        readBuffer.unmap()
      } catch {
        // already unmapped / never mapped
      }
      readBuffer.destroy()
    }
  }

  /**
   * Check if renderer is initialized.
   */
  get initialized(): boolean {
    return this._initialized
  }

  private _resetDeviceResources(): void {
    this.textures = []
    this.pendingDestroyTextures = []
    this.quadDataBuffers = []
    this.uniformBuffer = null
    this.pipeline = null
    this.sampler = null
    this.bindGroupLayout = null
    this.premulScratch = null
    this.device = null
    this.context = null
    this._initialized = false
    this._initPromise = null
    this._copyExternalImageSupported = false
    this._maxTextureDimension2D = Number.POSITIVE_INFINITY
  }

  /**
   * Destroy all resources.
   */
  destroy(): void {
    for (const tex of this.textures) {
      tex?.texture.destroy()
    }
    for (const tex of this.pendingDestroyTextures) {
      tex.destroy()
    }
    this.uniformBuffer?.destroy()
    for (const buf of this.quadDataBuffers) {
      buf?.destroy()
    }

    const device = this.device
    this._resetDeviceResources()
    this._canvas = null
    this._lastCanvasWidth = 0
    this._lastCanvasHeight = 0
    device?.destroy()
  }
}
