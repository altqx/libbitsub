import type {
  SubtitleData,
  SubtitleFrameCanvasOptions,
  SubtitleFrameCanvasTarget,
  SubtitleFrameCropMode,
  SubtitleFrameRenderOptions,
  SubtitleRenderedFrameData
} from './types'
import { getSubtitleBounds } from './utils'

const IS_LITTLE_ENDIAN = new Uint8Array(new Uint32Array([0x01020304]).buffer)[0] === 0x04

function blendSourceOver(dst: Uint8ClampedArray, dstIndex: number, src: Uint8ClampedArray, srcIndex: number): void {
  const srcAlpha = src[srcIndex + 3]
  if (srcAlpha === 0) return

  if (srcAlpha === 255) {
    dst[dstIndex] = src[srcIndex]
    dst[dstIndex + 1] = src[srcIndex + 1]
    dst[dstIndex + 2] = src[srcIndex + 2]
    dst[dstIndex + 3] = 255
    return
  }

  const dstAlpha = dst[dstIndex + 3]
  if (dstAlpha === 0) {
    dst[dstIndex] = src[srcIndex]
    dst[dstIndex + 1] = src[srcIndex + 1]
    dst[dstIndex + 2] = src[srcIndex + 2]
    dst[dstIndex + 3] = srcAlpha
    return
  }

  const srcAlphaNorm = srcAlpha / 255
  const dstAlphaNorm = dstAlpha / 255
  const outAlphaNorm = srcAlphaNorm + dstAlphaNorm * (1 - srcAlphaNorm)

  if (outAlphaNorm <= 0) {
    dst[dstIndex] = 0
    dst[dstIndex + 1] = 0
    dst[dstIndex + 2] = 0
    dst[dstIndex + 3] = 0
    return
  }

  const srcRed = src[srcIndex] * srcAlphaNorm
  const srcGreen = src[srcIndex + 1] * srcAlphaNorm
  const srcBlue = src[srcIndex + 2] * srcAlphaNorm
  const dstRed = dst[dstIndex] * dstAlphaNorm
  const dstGreen = dst[dstIndex + 1] * dstAlphaNorm
  const dstBlue = dst[dstIndex + 2] * dstAlphaNorm

  dst[dstIndex] = Math.round((srcRed + dstRed * (1 - srcAlphaNorm)) / outAlphaNorm)
  dst[dstIndex + 1] = Math.round((srcGreen + dstGreen * (1 - srcAlphaNorm)) / outAlphaNorm)
  dst[dstIndex + 2] = Math.round((srcBlue + dstBlue * (1 - srcAlphaNorm)) / outAlphaNorm)
  dst[dstIndex + 3] = Math.round(outAlphaNorm * 255)
}

function resolveCropMode(
  frame: SubtitleData | SubtitleRenderedFrameData,
  options?: SubtitleFrameRenderOptions
): SubtitleFrameCropMode {
  if ('imageData' in frame) {
    return options?.crop ?? frame.crop
  }

  return options?.crop ?? 'bounds'
}

function getEmptyFrameSize(
  frame: SubtitleData | SubtitleRenderedFrameData,
  crop: SubtitleFrameCropMode
): { width: number; height: number } {
  if (crop === 'screen') {
    const width = 'imageData' in frame ? frame.screenWidth : frame.width
    const height = 'imageData' in frame ? frame.screenHeight : frame.height
    return {
      width: Math.max(1, width),
      height: Math.max(1, height)
    }
  }

  return { width: 1, height: 1 }
}

function isCanvasContext(
  target: SubtitleFrameCanvasTarget
): target is CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D {
  return 'putImageData' in target && 'canvas' in target
}

function resizeCanvas(canvas: HTMLCanvasElement | OffscreenCanvas, width: number, height: number): void {
  canvas.width = width
  canvas.height = height
}

function createCanvas(width: number, height: number): HTMLCanvasElement | OffscreenCanvas {
  if (typeof OffscreenCanvas !== 'undefined') {
    return new OffscreenCanvas(width, height)
  }

  if (typeof document !== 'undefined') {
    const canvas = document.createElement('canvas')
    canvas.width = width
    canvas.height = height
    return canvas
  }

  throw new Error('Canvas export requires OffscreenCanvas or document.createElement("canvas").')
}

function getCanvasContext(
  canvas: HTMLCanvasElement | OffscreenCanvas
): CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D {
  const context = canvas.getContext('2d')
  if (!context) {
    throw new Error('Could not acquire a 2D canvas context for subtitle frame export.')
  }

  return context
}

function isHtmlCanvas(canvas: HTMLCanvasElement | OffscreenCanvas): canvas is HTMLCanvasElement {
  return 'toBlob' in canvas
}

function cropRenderedFrameToBounds(
  frame: SubtitleRenderedFrameData,
  options: SubtitleFrameRenderOptions
): SubtitleRenderedFrameData | null {
  const bounds = frame.bounds
  if (!bounds || bounds.width <= 0 || bounds.height <= 0) {
    return null
  }

  const targetWidth = bounds.width
  const targetHeight = bounds.height
  const maxPixels = options.maxPixels ?? DEFAULT_MAX_EXPORT_PIXELS
  if (
    !Number.isSafeInteger(targetWidth) ||
    !Number.isSafeInteger(targetHeight) ||
    targetWidth * targetHeight > maxPixels
  ) {
    throw new RangeError(`Subtitle frame export of ${targetWidth}x${targetHeight} exceeds the ${maxPixels} pixel limit`)
  }

  const src = frame.imageData.data
  const srcWidth = frame.imageData.width
  const srcHeight = frame.imageData.height
  const output = new Uint8ClampedArray(targetWidth * targetHeight * 4)

  if (srcWidth > 0 && srcHeight > 0) {
    const dstX = frame.offsetX - bounds.x
    const dstY = frame.offsetY - bounds.y
    const startX = Math.max(0, dstX)
    const startY = Math.max(0, dstY)
    const endX = Math.min(targetWidth, dstX + srcWidth)
    const endY = Math.min(targetHeight, dstY + srcHeight)

    if (startX < endX && startY < endY) {
      const expectedSrcBytes = srcWidth * srcHeight * 4
      if (
        IS_LITTLE_ENDIAN &&
        (output.byteOffset & 3) === 0 &&
        (src.byteOffset & 3) === 0 &&
        src.byteLength >= expectedSrcBytes
      ) {
        const output32 = new Uint32Array(output.buffer, output.byteOffset, targetWidth * targetHeight)
        const src32 = new Uint32Array(src.buffer, src.byteOffset, srcWidth * srcHeight)
        copyNonOverlappingU32(output32, targetWidth, src32, srcWidth, dstX, dstY, startX, startY, endX, endY)
      } else {
        for (let y = startY; y < endY; y += 1) {
          const srcY = y - dstY
          for (let x = startX; x < endX; x += 1) {
            const srcX = x - dstX
            const srcIndex = (srcY * srcWidth + srcX) * 4
            const dstIndex = (y * targetWidth + x) * 4
            blendSourceOver(output, dstIndex, src, srcIndex)
          }
        }
      }
    }
  }

  return {
    imageData: new ImageData(output, targetWidth, targetHeight),
    bounds: { ...bounds },
    offsetX: bounds.x,
    offsetY: bounds.y,
    screenWidth: frame.screenWidth,
    screenHeight: frame.screenHeight,
    crop: 'bounds',
    compositionCount: frame.compositionCount
  }
}

function normalizeRenderedFrame(
  frame: SubtitleData | SubtitleRenderedFrameData,
  options?: SubtitleFrameRenderOptions
): SubtitleRenderedFrameData | null {
  if ('imageData' in frame) {
    if (!options?.crop || options.crop === frame.crop) {
      return frame
    }

    if (options.crop === 'bounds') {
      return cropRenderedFrameToBounds(frame, options)
    }

    const rendered = renderFrameData(
      {
        width: frame.screenWidth,
        height: frame.screenHeight,
        compositionData: [
          {
            pixelData: frame.imageData,
            x: frame.offsetX,
            y: frame.offsetY
          }
        ]
      },
      options
    )
    if (!rendered) return null
    return {
      ...rendered,
      bounds: frame.bounds ? { ...frame.bounds } : null,
      compositionCount: frame.compositionCount
    }
  }

  return renderFrameData(frame, options)
}

const DEFAULT_MAX_EXPORT_PIXELS = 16_777_216

function copyExactBoundsComposition(src: Uint8ClampedArray, totalPixels: number): Uint8ClampedArray<ArrayBuffer> {
  const expectedBytes = totalPixels * 4
  const output = new Uint8ClampedArray(src.byteLength === expectedBytes ? src : src.subarray(0, expectedBytes))
  const output32 = new Uint32Array(output.buffer, output.byteOffset, totalPixels)
  for (let i = 0; i < totalPixels; i += 1) {
    if ((output32[i] - 1) >>> 0 < 0x00ffffff) {
      output32[i] = 0
    }
  }
  return output
}

function copyNonOverlappingU32(
  output32: Uint32Array,
  targetWidth: number,
  src32: Uint32Array,
  srcWidth: number,
  dstX: number,
  dstY: number,
  startX: number,
  startY: number,
  endX: number,
  endY: number
): void {
  if (startX === 0 && endX === targetWidth && dstX === 0 && srcWidth === targetWidth) {
    let si = (startY - dstY) * srcWidth
    let di = startY * targetWidth
    const diEnd = endY * targetWidth
    for (; di < diEnd; di += 1, si += 1) {
      const sp = src32[si]
      if (sp >= 0x01000000) {
        output32[di] = sp
      }
    }
    return
  }

  const copyWidth = endX - startX
  for (let y = startY; y < endY; y += 1) {
    let si = (y - dstY) * srcWidth + (startX - dstX)
    let di = y * targetWidth + startX
    const diEnd = di + copyWidth
    for (; di < diEnd; di += 1, si += 1) {
      const sp = src32[si]
      if (sp >= 0x01000000) {
        output32[di] = sp
      }
    }
  }
}

function blendOverlappingU32(
  output32: Uint32Array,
  targetWidth: number,
  src32: Uint32Array,
  srcWidth: number,
  dstX: number,
  dstY: number,
  startX: number,
  startY: number,
  endX: number,
  endY: number
): void {
  const copyWidth = endX - startX
  for (let y = startY; y < endY; y += 1) {
    let si = (y - dstY) * srcWidth + (startX - dstX)
    let di = y * targetWidth + startX
    const diEnd = di + copyWidth
    for (; di < diEnd; di += 1, si += 1) {
      const sp = src32[si]
      const sa = sp >>> 24
      if (sa === 0) continue

      if (sa === 255) {
        output32[di] = sp
        continue
      }

      const dp = output32[di]
      const da = dp >>> 24
      if (da === 0) {
        output32[di] = sp
        continue
      }

      const srcAlphaNorm = sa / 255
      const dstAlphaNorm = da / 255
      const invSrcAlpha = 1 - srcAlphaNorm
      const outAlphaNorm = srcAlphaNorm + dstAlphaNorm * invSrcAlpha

      if (outAlphaNorm <= 0) {
        output32[di] = 0
        continue
      }

      const srcRed = (sp & 0xff) * srcAlphaNorm
      const srcGreen = ((sp >>> 8) & 0xff) * srcAlphaNorm
      const srcBlue = ((sp >>> 16) & 0xff) * srcAlphaNorm
      const dstRed = (dp & 0xff) * dstAlphaNorm
      const dstGreen = ((dp >>> 8) & 0xff) * dstAlphaNorm
      const dstBlue = ((dp >>> 16) & 0xff) * dstAlphaNorm

      const r = Math.round((srcRed + dstRed * invSrcAlpha) / outAlphaNorm)
      const g = Math.round((srcGreen + dstGreen * invSrcAlpha) / outAlphaNorm)
      const b = Math.round((srcBlue + dstBlue * invSrcAlpha) / outAlphaNorm)
      const a = Math.round(outAlphaNorm * 255)
      output32[di] = ((a << 24) | (b << 16) | (g << 8) | r) >>> 0
    }
  }
}

/** Compose a subtitle frame into RGBA pixels. */
export function renderFrameData(
  frame: SubtitleData,
  options: SubtitleFrameRenderOptions = {}
): SubtitleRenderedFrameData | null {
  const crop = options.crop ?? 'bounds'
  const bounds = getSubtitleBounds(frame)

  if (!bounds && crop === 'bounds') {
    return null
  }

  const offsetX = crop === 'screen' ? 0 : (bounds?.x ?? 0)
  const offsetY = crop === 'screen' ? 0 : (bounds?.y ?? 0)
  const targetWidth = Math.max(1, crop === 'screen' ? frame.width : (bounds?.width ?? 1))
  const targetHeight = Math.max(1, crop === 'screen' ? frame.height : (bounds?.height ?? 1))
  const maxPixels = options.maxPixels ?? DEFAULT_MAX_EXPORT_PIXELS
  if (
    !Number.isSafeInteger(targetWidth) ||
    !Number.isSafeInteger(targetHeight) ||
    targetWidth * targetHeight > maxPixels
  ) {
    throw new RangeError(`Subtitle frame export of ${targetWidth}x${targetHeight} exceeds the ${maxPixels} pixel limit`)
  }

  if (frame.compositionData.length === 1) {
    const comp = frame.compositionData[0]
    const src = comp.pixelData.data
    const expectedSrcBytes = targetWidth * targetHeight * 4
    if (
      IS_LITTLE_ENDIAN &&
      comp.x === offsetX &&
      comp.y === offsetY &&
      comp.pixelData.width === targetWidth &&
      comp.pixelData.height === targetHeight &&
      src.byteLength >= expectedSrcBytes
    ) {
      const output = copyExactBoundsComposition(src, targetWidth * targetHeight)
      return {
        imageData: new ImageData(output, targetWidth, targetHeight),
        bounds,
        offsetX,
        offsetY,
        screenWidth: frame.width,
        screenHeight: frame.height,
        crop,
        compositionCount: 1
      }
    }
  }

  const output = new Uint8ClampedArray(targetWidth * targetHeight * 4)
  const output32 =
    IS_LITTLE_ENDIAN && (output.byteOffset & 3) === 0
      ? new Uint32Array(output.buffer, output.byteOffset, targetWidth * targetHeight)
      : null
  const drawnRects: Array<{ startX: number; startY: number; endX: number; endY: number }> = []

  for (const composition of frame.compositionData) {
    const src = composition.pixelData.data
    const srcWidth = composition.pixelData.width
    const srcHeight = composition.pixelData.height

    if (srcWidth <= 0 || srcHeight <= 0) continue

    const dstX = composition.x - offsetX
    const dstY = composition.y - offsetY
    const startX = Math.max(0, dstX)
    const startY = Math.max(0, dstY)
    const endX = Math.min(targetWidth, dstX + srcWidth)
    const endY = Math.min(targetHeight, dstY + srcHeight)

    if (startX >= endX || startY >= endY) continue

    let overlaps = false
    for (let j = 0; j < drawnRects.length; j += 1) {
      const prev = drawnRects[j]
      if (startX < prev.endX && endX > prev.startX && startY < prev.endY && endY > prev.startY) {
        overlaps = true
        break
      }
    }

    const expectedSrcBytes = srcWidth * srcHeight * 4
    if (output32 && (src.byteOffset & 3) === 0 && src.byteLength >= expectedSrcBytes) {
      const src32 = new Uint32Array(src.buffer, src.byteOffset, srcWidth * srcHeight)
      if (!overlaps) {
        copyNonOverlappingU32(output32, targetWidth, src32, srcWidth, dstX, dstY, startX, startY, endX, endY)
      } else {
        blendOverlappingU32(output32, targetWidth, src32, srcWidth, dstX, dstY, startX, startY, endX, endY)
      }
    } else {
      for (let y = startY; y < endY; y += 1) {
        const srcY = y - dstY

        for (let x = startX; x < endX; x += 1) {
          const srcX = x - dstX
          const srcIndex = (srcY * srcWidth + srcX) * 4
          const dstIndex = (y * targetWidth + x) * 4
          blendSourceOver(output, dstIndex, src, srcIndex)
        }
      }
    }

    drawnRects.push({ startX, startY, endX, endY })
  }

  return {
    imageData: new ImageData(output, targetWidth, targetHeight),
    bounds,
    offsetX,
    offsetY,
    screenWidth: frame.width,
    screenHeight: frame.height,
    crop,
    compositionCount: frame.compositionData.length
  }
}

/** Draw rendered frame data onto a canvas. */
export function toCanvas(
  frame: SubtitleData | SubtitleRenderedFrameData,
  target?: SubtitleFrameCanvasTarget,
  options: SubtitleFrameCanvasOptions = {}
): HTMLCanvasElement | OffscreenCanvas {
  const rendered = normalizeRenderedFrame(frame, options)
  const crop = resolveCropMode(frame, options)
  const fallbackSize = rendered
    ? { width: rendered.imageData.width, height: rendered.imageData.height }
    : getEmptyFrameSize(frame, crop)

  let canvas: HTMLCanvasElement | OffscreenCanvas
  let context: CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D

  if (target) {
    if (isCanvasContext(target)) {
      canvas = target.canvas
      context = target
    } else {
      canvas = target
      context = getCanvasContext(canvas)
    }
  } else {
    canvas = createCanvas(fallbackSize.width, fallbackSize.height)
    context = getCanvasContext(canvas)
  }

  const resizeTarget = options.resizeCanvas ?? (target ? !isCanvasContext(target) : true)
  if (resizeTarget) {
    resizeCanvas(canvas, fallbackSize.width, fallbackSize.height)
    context = getCanvasContext(canvas)
  }

  const clearCanvas = options.clearCanvas ?? !resizeTarget
  if (clearCanvas) {
    context.clearRect(0, 0, canvas.width, canvas.height)
  }

  if (rendered) {
    const drawX = resizeTarget ? 0 : rendered.offsetX
    const drawY = resizeTarget ? 0 : rendered.offsetY
    context.putImageData(rendered.imageData, drawX, drawY)
  }

  return canvas
}

/** Create an ImageBitmap from rendered frame data. */
export async function toImageBitmap(
  frame: SubtitleData | SubtitleRenderedFrameData,
  options: SubtitleFrameRenderOptions = {}
): Promise<ImageBitmap> {
  const rendered = normalizeRenderedFrame(frame, options)
  if (rendered && typeof createImageBitmap === 'function') {
    return createImageBitmap(rendered.imageData)
  }

  const canvas = toCanvas(frame, undefined, {
    ...options,
    resizeCanvas: true,
    clearCanvas: false
  })

  if (typeof createImageBitmap === 'function') {
    return createImageBitmap(canvas)
  }

  if ('transferToImageBitmap' in canvas && typeof canvas.transferToImageBitmap === 'function') {
    return canvas.transferToImageBitmap()
  }

  throw new Error('ImageBitmap export requires createImageBitmap() or OffscreenCanvas.transferToImageBitmap().')
}

/** Encode rendered frame data as an image Blob. */
export async function toBlob(
  frame: SubtitleData | SubtitleRenderedFrameData,
  type: string = 'image/png',
  quality?: number,
  options: SubtitleFrameRenderOptions = {}
): Promise<Blob> {
  const canvas = toCanvas(frame, undefined, {
    ...options,
    resizeCanvas: true,
    clearCanvas: false
  })

  if ('convertToBlob' in canvas && typeof canvas.convertToBlob === 'function') {
    return canvas.convertToBlob({ type, quality })
  }

  if (!isHtmlCanvas(canvas)) {
    throw new Error('Blob export requires HTMLCanvasElement.toBlob() or OffscreenCanvas.convertToBlob().')
  }

  return new Promise<Blob>((resolve, reject) => {
    canvas.toBlob(
      (blob: Blob | null) => {
        if (blob) {
          resolve(blob)
          return
        }

        reject(new Error('Failed to encode subtitle frame blob.'))
      },
      type,
      quality
    )
  })
}
