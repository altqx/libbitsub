import type { SubtitleCompositionData } from './types'

// GLSL ES 3.00 Vertex Shader
// Uses gl_VertexID to generate unit-quad positions without a vertex buffer
const VERTEX_SHADER_SRC = /* glsl */ `#version 300 es

uniform vec2 u_resolution;
uniform vec4 u_destRect; // x, y, w, h in pixels
uniform vec2 u_uvScale;  // activeW / capW, activeH / capH

out vec2 v_texCoord;

void main() {
  // Generate unit-square positions for two-triangle quad (CCW)
  vec2 unitPos;
  if (gl_VertexID == 0) unitPos = vec2(0.0, 0.0);
  else if (gl_VertexID == 1) unitPos = vec2(1.0, 0.0);
  else if (gl_VertexID == 2) unitPos = vec2(0.0, 1.0);
  else if (gl_VertexID == 3) unitPos = vec2(1.0, 0.0);
  else if (gl_VertexID == 4) unitPos = vec2(1.0, 1.0);
  else                       unitPos = vec2(0.0, 1.0);

  v_texCoord = unitPos * u_uvScale;

  // Convert pixel position to clip space
  vec2 pixelPos = u_destRect.xy + unitPos * u_destRect.zw;
  vec2 clipPos = (pixelPos / u_resolution) * 2.0 - 1.0;
  clipPos.y = -clipPos.y; // Flip Y for canvas coordinates

  gl_Position = vec4(clipPos, 0.0, 1.0);
}
`

// GLSL ES 3.00 Fragment Shader - sample RGBA texture clamped to active sub-rect
const FRAGMENT_SHADER_SRC = /* glsl */ `#version 300 es
precision highp float;

uniform sampler2D u_texture;
uniform float u_opacity;
uniform vec4 u_uvBounds; // minU, minV, maxU, maxV (half-texel inset within pooled texture)

in vec2 v_texCoord;
out vec4 outColor;

void main() {
  // Clamp to active sub-rect texel centers so LINEAR filtering never bleeds stale texels.
  vec2 uv = clamp(v_texCoord, u_uvBounds.xy, u_uvBounds.zw);
  // Texture is pre-multiplied alpha; output as-is for premultiplied blending
  outColor = texture(u_texture, uv) * u_opacity;
}
`

const MAX_POOLED_SLOTS = 8
const SHRINK_MIN_PIXELS = 1024 * 1024 // 4 MiB RGBA threshold before reclaiming oversized pooled textures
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
  texture: WebGLTexture
  capacityWidth: number
  capacityHeight: number
  /** Active uploaded dimensions for the cached sourceData. */
  width: number
  height: number
  /** Reference to the last uploaded source pixel data – used to skip redundant upload. */
  sourceData: Uint8ClampedArray | null
}

/** Cached result of the WebGL2 support check (null = not yet tested). */
let _webgl2Supported: boolean | null = null

/**
 * Check if WebGL2 is supported in the current browser.
 * Result is cached after the first call.
 */
export function isWebGL2Supported(): boolean {
  if (_webgl2Supported !== null) return _webgl2Supported
  if (typeof document === 'undefined') return (_webgl2Supported = false)
  try {
    const canvas = document.createElement('canvas')
    _webgl2Supported = !!canvas.getContext('webgl2')
  } catch {
    _webgl2Supported = false
  }
  return _webgl2Supported
}

/**
 * WebGL2-based subtitle renderer.
 * Uploads RGBA bitmap data to GPU textures and renders textured quads.
 * Uses premultiplied alpha blending to match WebGPU renderer output.
 */
export class WebGL2Renderer {
  private gl: WebGL2RenderingContext | null = null
  private program: WebGLProgram | null = null
  private vao: WebGLVertexArrayObject | null = null

  // Cached uniform locations
  private uResolution: WebGLUniformLocation | null = null
  private uDestRect: WebGLUniformLocation | null = null
  private uUvScale: WebGLUniformLocation | null = null
  private uUvBounds: WebGLUniformLocation | null = null
  private uTexture: WebGLUniformLocation | null = null
  private uOpacity: WebGLUniformLocation | null = null

  // Texture pool for compositions (indexed by slot)
  private textures: (TextureInfo | undefined)[] = []
  private premulScratch: Uint8Array | null = null
  private _useUnpackPremultiply = false
  private _maxTextureSize = Number.POSITIVE_INFINITY
  private _contextLost = false
  private _onContextLost: ((event: Event) => void) | null = null
  private _onContextRestored: (() => void) | null = null

  private _canvas: HTMLCanvasElement | null = null
  private _initialized = false
  private _width = 0
  private _height = 0

  /**
   * Initialize the WebGL2 renderer.
   * Kept async for API parity with WebGPURenderer, but WebGL2 init is synchronous.
   */
  async init(): Promise<void> {
    // No-op – actual init happens in setCanvas once we have a canvas element.
  }

  private _detachContextListeners(): void {
    if (!this._canvas || typeof this._canvas.removeEventListener !== 'function') return
    if (this._onContextLost) {
      this._canvas.removeEventListener('webglcontextlost', this._onContextLost)
      this._onContextLost = null
    }
    if (this._onContextRestored) {
      this._canvas.removeEventListener('webglcontextrestored', this._onContextRestored)
      this._onContextRestored = null
    }
  }

  private _initGLState(gl: WebGL2RenderingContext, width: number, height: number): void {
    // Compile and link shader program
    const vertShader = this._compileShader(gl.VERTEX_SHADER, VERTEX_SHADER_SRC)
    const fragShader = this._compileShader(gl.FRAGMENT_SHADER, FRAGMENT_SHADER_SRC)

    const program = gl.createProgram()
    if (!program) throw new Error('Failed to create WebGL2 program')

    gl.attachShader(program, vertShader)
    gl.attachShader(program, fragShader)
    gl.linkProgram(program)

    gl.deleteShader(vertShader)
    gl.deleteShader(fragShader)

    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      const log = gl.getProgramInfoLog(program)
      gl.deleteProgram(program)
      throw new Error('WebGL2 program link failed: ' + log)
    }

    this.program = program
    gl.useProgram(program)

    // Cache uniform locations
    this.uResolution = gl.getUniformLocation(program, 'u_resolution')
    this.uDestRect = gl.getUniformLocation(program, 'u_destRect')
    this.uUvScale = gl.getUniformLocation(program, 'u_uvScale')
    this.uUvBounds = gl.getUniformLocation(program, 'u_uvBounds')
    this.uTexture = gl.getUniformLocation(program, 'u_texture')
    this.uOpacity = gl.getUniformLocation(program, 'u_opacity')

    // VAO (required in WebGL2 even without vertex attributes)
    this.vao = gl.createVertexArray()
    gl.bindVertexArray(this.vao)

    // Query max texture size if supported so pooled rounding never exceeds hardware limits.
    if (typeof gl.getParameter === 'function' && typeof gl.MAX_TEXTURE_SIZE === 'number') {
      const limit = gl.getParameter(gl.MAX_TEXTURE_SIZE)
      if (typeof limit === 'number' && Number.isFinite(limit) && limit > 0) {
        this._maxTextureSize = limit
      }
    }

    // Set initial state
    gl.uniform2f(this.uResolution, width, height)
    gl.uniform1i(this.uTexture, 0)
    gl.uniform1f(this.uOpacity, 1)

    // Let WebGL premultiply alpha natively on upload when pixelStorei is available.
    this._useUnpackPremultiply =
      typeof gl.pixelStorei === 'function' && typeof gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL === 'number'
    if (this._useUnpackPremultiply) {
      gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, true)
      if (typeof gl.UNPACK_ALIGNMENT === 'number') {
        gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1)
      }
    }

    // Premultiplied alpha blending: src=ONE, dst=ONE_MINUS_SRC_ALPHA
    gl.enable(gl.BLEND)
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA)

    gl.viewport(0, 0, width, height)
  }

  private _isContextLost(): boolean {
    if (this._contextLost) return true
    if (this.gl && typeof this.gl.isContextLost === 'function' && this.gl.isContextLost()) {
      return true
    }
    return false
  }

  /**
   * Configure the canvas for WebGL2 rendering.
   */
  async setCanvas(canvas: HTMLCanvasElement, width: number, height: number): Promise<void> {
    this._detachContextListeners()
    this._canvas = canvas
    canvas.width = width
    canvas.height = height
    this._width = width
    this._height = height
    this._contextLost = false

    const gl = canvas.getContext('webgl2', {
      alpha: true,
      premultipliedAlpha: true,
      antialias: false,
      depth: false,
      stencil: false
    })

    if (!gl) {
      throw new Error('Could not get WebGL2 context')
    }

    this.gl = gl
    this._initGLState(gl, width, height)

    if (typeof canvas.addEventListener === 'function') {
      this._onContextLost = (event: Event) => {
        if (typeof event?.preventDefault === 'function') event.preventDefault()
        this._contextLost = true
        // Discard stale GPU handles immediately; WebGL context loss invalidates all objects.
        this.textures = []
        this.premulScratch = null
        this.program = null
        this.vao = null
        this.uResolution = null
        this.uDestRect = null
        this.uUvScale = null
        this.uUvBounds = null
        this.uTexture = null
        this.uOpacity = null
      }
      this._onContextRestored = () => {
        if (!this.gl || !this._canvas) return
        try {
          this._contextLost = false
          this._initGLState(this.gl, this._canvas.width || this._width, this._canvas.height || this._height)
        } catch {
          this._contextLost = true
        }
      }
      canvas.addEventListener('webglcontextlost', this._onContextLost)
      canvas.addEventListener('webglcontextrestored', this._onContextRestored)
    }

    this._initialized = true
    console.log('[libbitsub] WebGL2 renderer initialized')
  }

  private _compileShader(type: GLenum, src: string): WebGLShader {
    const gl = this.gl!
    const shader = gl.createShader(type)
    if (!shader) throw new Error('Failed to create shader')
    gl.shaderSource(shader, src)
    gl.compileShader(shader)
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      const log = gl.getShaderInfoLog(shader)
      gl.deleteShader(shader)
      throw new Error('Shader compile error: ' + log)
    }
    return shader
  }

  /**
   * Update canvas dimensions.
   */
  updateSize(width: number, height: number): void {
    if (!this.gl || !this._canvas || width <= 0 || height <= 0 || this._isContextLost()) return
    if (
      width === this._width &&
      height === this._height &&
      this._canvas.width === width &&
      this._canvas.height === height
    ) {
      return
    }

    this._canvas.width = width
    this._canvas.height = height
    this._width = width
    this._height = height

    this.gl.viewport(0, 0, width, height)
    if (this.program) {
      this.gl.useProgram(this.program)
      this.gl.uniform2f(this.uResolution, width, height)
    }
  }

  private _ensureTexture(index: number, width: number, height: number): TextureInfo {
    const gl = this.gl!
    const existing = this.textures[index]
    let shrink = false

    if (existing) {
      const fits = existing.capacityWidth >= width && existing.capacityHeight >= height
      const existingPixels = existing.capacityWidth * existing.capacityHeight
      const neededPixels = width * height
      // Only reclaim if the pooled texture is huge and >4x oversized for the current cue.
      shrink = existingPixels > SHRINK_MIN_PIXELS && existingPixels > neededPixels * 4
      if (fits && !shrink) {
        return existing
      }
      gl.deleteTexture(existing.texture)
    }

    // Grow monotonically on both axes so width/height fluctuations don't thrash reallocation.
    const targetW = nextPooledDim(width, this._maxTextureSize)
    const targetH = nextPooledDim(height, this._maxTextureSize)
    const capacityWidth = existing && !shrink ? Math.max(existing.capacityWidth, targetW) : targetW
    const capacityHeight = existing && !shrink ? Math.max(existing.capacityHeight, targetH) : targetH
    const texture = gl.createTexture()
    if (!texture) throw new Error('Failed to create WebGL2 texture')

    gl.bindTexture(gl.TEXTURE_2D, texture)
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR)
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR)
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE)
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE)
    // Allocate storage at pooled capacity
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, capacityWidth, capacityHeight, 0, gl.RGBA, gl.UNSIGNED_BYTE, null)

    const info: TextureInfo = {
      texture,
      capacityWidth,
      capacityHeight,
      width: 0,
      height: 0,
      sourceData: null
    }
    this.textures[index] = info
    return info
  }

  private _getPremulScratch(byteLength: number): Uint8Array {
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
    if (!this.gl || !this.program || !this._canvas || this._isContextLost()) return

    const gl = this.gl
    gl.useProgram(this.program)
    gl.bindVertexArray(this.vao)

    gl.clearColor(0, 0, 0, 0)
    gl.clear(gl.COLOR_BUFFER_BIT)

    gl.activeTexture(gl.TEXTURE0)
    gl.uniform1f(this.uOpacity, opacity)

    for (let i = 0; i < compositions.length; i++) {
      const comp = compositions[i]
      const { pixelData, x, y } = comp
      const { width, height, data } = pixelData

      if (width <= 0 || height <= 0) continue

      const info = this._ensureTexture(i, width, height)
      gl.bindTexture(gl.TEXTURE_2D, info.texture)

      // Only re-upload if the source ImageData buffer or dimensions changed
      if (info.sourceData !== data || info.width !== width || info.height !== height) {
        if (this._useUnpackPremultiply) {
          if (typeof ImageData !== 'undefined' && pixelData instanceof ImageData) {
            gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixelData)
          } else {
            const view = new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
            gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, view)
          }
        } else {
          const uploadData = this._getPremulScratch(data.length)
          premultiplyRgbaInto(data, uploadData)
          gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, uploadData)
        }
        info.sourceData = data
        info.width = width
        info.height = height
      }

      const invCapW = 1 / info.capacityWidth
      const invCapH = 1 / info.capacityHeight
      const minU = 0.5 * invCapW
      const minV = 0.5 * invCapH
      const maxU = Math.max(minU, (width - 0.5) * invCapW)
      const maxV = Math.max(minV, (height - 0.5) * invCapH)
      gl.uniform2f(this.uUvScale, width * invCapW, height * invCapH)
      gl.uniform4f(this.uUvBounds, minU, minV, maxU, maxV)

      // Calculate scaled position and size (mirrors WebGPU renderer maths)
      const scaledWidth = width * scaleX
      const scaledHeight = height * scaleY
      const adjustedX = x * scaleX + shiftX
      const adjustedY = y * scaleY + shiftY

      gl.uniform4f(this.uDestRect, adjustedX, adjustedY, scaledWidth, scaledHeight)

      // Draw 6 vertices for the two-triangle quad
      gl.drawArrays(gl.TRIANGLES, 0, 6)
    }

    // Retain up to MAX_POOLED_SLOTS textures across 2<->1 composition oscillations; free excess slots.
    const keepSlots = Math.max(compositions.length, MAX_POOLED_SLOTS)
    if (this.textures.length > keepSlots) {
      for (let i = keepSlots; i < this.textures.length; i++) {
        const stale = this.textures[i]
        if (stale) gl.deleteTexture(stale.texture)
      }
      this.textures.length = keepSlots
    }
  }

  /**
   * Clear the canvas.
   */
  clear(): void {
    if (!this.gl || this._isContextLost()) return
    this.gl.clearColor(0, 0, 0, 0)
    this.gl.clear(this.gl.COLOR_BUFFER_BIT)
  }

  /**
   * Read back the current framebuffer as straight (non-premultiplied) RGBA.
   * Intended for visual-regression / golden-image tests.
   */
  readPixels(): { data: Uint8ClampedArray; width: number; height: number } {
    if (!this.gl || !this._canvas) {
      return { data: new Uint8ClampedArray(0), width: 0, height: 0 }
    }

    const width = this._canvas.width
    const height = this._canvas.height
    const gl = this.gl
    const raw = new Uint8Array(width * height * 4)
    gl.pixelStorei(gl.PACK_ALIGNMENT, 1)
    gl.readPixels(0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, raw)

    // WebGL origin is bottom-left; flip to top-left ImageData orientation.
    const data = new Uint8ClampedArray(raw.length)
    const rowBytes = width * 4
    for (let y = 0; y < height; y += 1) {
      const srcOffset = (height - 1 - y) * rowBytes
      const dstOffset = y * rowBytes
      data.set(raw.subarray(srcOffset, srcOffset + rowBytes), dstOffset)
    }

    // Convert premultiplied framebuffer samples back to straight alpha.
    for (let i = 0; i < data.length; i += 4) {
      const a = data[i + 3]
      if (a > 0 && a < 255) {
        const inv = 255 / a
        data[i] = Math.min(255, Math.round(data[i] * inv))
        data[i + 1] = Math.min(255, Math.round(data[i + 1] * inv))
        data[i + 2] = Math.min(255, Math.round(data[i + 2] * inv))
      }
    }

    return { data, width, height }
  }

  /**
   * Check if renderer is initialized.
   */
  get initialized(): boolean {
    return this._initialized
  }

  /**
   * Destroy all GPU resources.
   */
  destroy(): void {
    this._detachContextListeners()
    const gl = this.gl
    if (gl && !this._isContextLost()) {
      for (const info of this.textures) {
        if (info) gl.deleteTexture(info.texture)
      }
      if (this.program) gl.deleteProgram(this.program)
      if (this.vao) gl.deleteVertexArray(this.vao)
    }

    this.textures = []
    this.premulScratch = null
    this.program = null
    this.vao = null
    this.uResolution = null
    this.uDestRect = null
    this.uUvScale = null
    this.uUvBounds = null
    this.uTexture = null
    this.uOpacity = null
    this.gl = null
    this._canvas = null
    this._initialized = false
    this._contextLost = false
    this._width = 0
    this._height = 0
  }
}
