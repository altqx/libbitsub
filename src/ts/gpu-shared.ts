export const MAX_POOLED_SLOTS = 8
export const SHRINK_MIN_PIXELS = 1024 * 1024
export const IS_LITTLE_ENDIAN = new Uint8Array(new Uint32Array([0x01020304]).buffer)[0] === 0x04

export function nextPooledDim(needed: number, maxDim = Number.POSITIVE_INFINITY): number {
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

export function shouldShrinkPooledTexture(
  capacityWidth: number,
  capacityHeight: number,
  neededWidth: number,
  neededHeight: number
): boolean {
  const existingPixels = capacityWidth * capacityHeight
  const neededPixels = neededWidth * neededHeight
  return existingPixels > SHRINK_MIN_PIXELS && existingPixels > neededPixels * 4
}

export function premultiplyRgbaInto(src: Uint8ClampedArray, dst: Uint8Array): void {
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

export function unpremultiplyRgbaInPlace(data: Uint8ClampedArray): void {
  for (let i = 0; i < data.length; i += 4) {
    const a = data[i + 3]
    if (a > 0 && a < 255) {
      const inv = 255 / a
      data[i] = Math.min(255, Math.round(data[i] * inv))
      data[i + 1] = Math.min(255, Math.round(data[i + 1] * inv))
      data[i + 2] = Math.min(255, Math.round(data[i + 2] * inv))
    }
  }
}

export class PremulScratch {
  private buffer: Uint8Array<ArrayBuffer> | null = null

  acquire(byteLength: number): Uint8Array<ArrayBuffer> {
    if (!this.buffer || this.buffer.byteLength < byteLength) {
      this.buffer = new Uint8Array(byteLength)
    }
    return this.buffer.byteLength === byteLength ? this.buffer : this.buffer.subarray(0, byteLength)
  }

  premultiply(src: Uint8ClampedArray): Uint8Array<ArrayBuffer> {
    const dst = this.acquire(src.length)
    premultiplyRgbaInto(src, dst)
    return dst
  }

  reset(): void {
    this.buffer = null
  }
}

export interface UvRegion {
  scaleU: number
  scaleV: number
  minU: number
  minV: number
  maxU: number
  maxV: number
}

export function createUvRegion(): UvRegion {
  return { scaleU: 0, scaleV: 0, minU: 0, minV: 0, maxU: 0, maxV: 0 }
}

export function computeUvRegion(
  width: number,
  height: number,
  capacityWidth: number,
  capacityHeight: number,
  out: UvRegion
): UvRegion {
  const invCapW = 1 / capacityWidth
  const invCapH = 1 / capacityHeight
  const minU = 0.5 * invCapW
  const minV = 0.5 * invCapH
  out.scaleU = width * invCapW
  out.scaleV = height * invCapH
  out.minU = minU
  out.minV = minV
  out.maxU = Math.max(minU, (width - 0.5) * invCapW)
  out.maxV = Math.max(minV, (height - 0.5) * invCapH)
  return out
}
