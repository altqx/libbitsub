import { afterAll, beforeAll, describe, expect, test } from 'bun:test'

import { renderFrameData } from './frame-export'
import type { SubtitleData, SubtitleFrameCropMode } from './types'
import { getSubtitleBounds } from './utils'

const originalImageData = globalThis.ImageData

/** Reference pixel-by-pixel Porter-Duff source-over oracle matching the original implementation. */
function referenceRenderFrameData(frame: SubtitleData, crop: SubtitleFrameCropMode): Uint8ClampedArray | null {
  const bounds = getSubtitleBounds(frame)
  if (!bounds && crop === 'bounds') return null

  const offsetX = crop === 'screen' ? 0 : (bounds?.x ?? 0)
  const offsetY = crop === 'screen' ? 0 : (bounds?.y ?? 0)
  const targetWidth = Math.max(1, crop === 'screen' ? frame.width : (bounds?.width ?? 1))
  const targetHeight = Math.max(1, crop === 'screen' ? frame.height : (bounds?.height ?? 1))
  const dst = new Uint8ClampedArray(targetWidth * targetHeight * 4)

  for (const comp of frame.compositionData) {
    const src = comp.pixelData.data
    const srcW = comp.pixelData.width
    const srcH = comp.pixelData.height
    if (srcW <= 0 || srcH <= 0) continue

    const dstX = comp.x - offsetX
    const dstY = comp.y - offsetY
    const startX = Math.max(0, dstX)
    const startY = Math.max(0, dstY)
    const endX = Math.min(targetWidth, dstX + srcW)
    const endY = Math.min(targetHeight, dstY + srcH)

    for (let y = startY; y < endY; y += 1) {
      const srcY = y - dstY
      for (let x = startX; x < endX; x += 1) {
        const srcX = x - dstX
        const si = (srcY * srcW + srcX) * 4
        const di = (y * targetWidth + x) * 4
        const sa = src[si + 3]
        if (sa === 0) continue
        if (sa === 255) {
          dst[di] = src[si]
          dst[di + 1] = src[si + 1]
          dst[di + 2] = src[si + 2]
          dst[di + 3] = 255
          continue
        }
        const da = dst[di + 3]
        if (da === 0) {
          dst[di] = src[si]
          dst[di + 1] = src[si + 1]
          dst[di + 2] = src[si + 2]
          dst[di + 3] = sa
          continue
        }
        const san = sa / 255
        const dan = da / 255
        const oan = san + dan * (1 - san)
        dst[di] = Math.round((src[si] * san + dst[di] * dan * (1 - san)) / oan)
        dst[di + 1] = Math.round((src[si + 1] * san + dst[di + 1] * dan * (1 - san)) / oan)
        dst[di + 2] = Math.round((src[si + 2] * san + dst[di + 2] * dan * (1 - san)) / oan)
        dst[di + 3] = Math.round(oan * 255)
      }
    }
  }
  return dst
}

function makePatternImageData(width: number, height: number, seed: number): ImageData {
  const data = new Uint8ClampedArray(width * height * 4)
  let s = seed >>> 0
  for (let i = 0; i < data.length; i += 4) {
    s = (Math.imul(s, 1664525) + 1013904223) >>> 0
    const mode = (s >>> 28) & 7
    data[i] = s & 0xff
    data[i + 1] = (s >>> 8) & 0xff
    data[i + 2] = (s >>> 16) & 0xff
    // Exercise alpha = 0 (with non-zero RGB!), alpha = 255, and semi-transparent 1..254
    data[i + 3] = mode === 0 ? 0 : mode === 1 ? 255 : 1 + ((s >>> 20) % 254)
  }
  return new ImageData(data, width, height)
}

function assertBitExact(frame: SubtitleData, crop: SubtitleFrameCropMode): void {
  const actual = renderFrameData(frame, { crop })
  const expected = referenceRenderFrameData(frame, crop)
  if (expected === null) {
    expect(actual).toBeNull()
    return
  }
  expect(actual).not.toBeNull()
  const actualData = actual!.imageData.data
  expect(actualData.length).toBe(expected.length)
  let maxDiff = 0
  for (let i = 0; i < expected.length; i += 1) {
    const diff = Math.abs(actualData[i] - expected[i])
    if (diff > maxDiff) maxDiff = diff
  }
  expect(maxDiff).toBe(0)
}

beforeAll(() => {
  if (typeof globalThis.ImageData === 'undefined') {
    globalThis.ImageData = class ImageData {
      data: Uint8ClampedArray
      width: number
      height: number
      colorSpace = 'srgb' as const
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
    } as unknown as typeof ImageData
  }
})

afterAll(() => {
  globalThis.ImageData = originalImageData
})

describe('renderFrameData bit-exact fast paths', () => {
  test('single composition matching bounds (including alpha=0 with non-zero RGB) is bit-exact', () => {
    const frame: SubtitleData = {
      width: 640,
      height: 360,
      compositionData: [{ x: 40, y: 200, pixelData: makePatternImageData(120, 48, 1) }]
    }
    assertBitExact(frame, 'bounds')
    assertBitExact(frame, 'screen')
  })

  test('two non-overlapping compositions are bit-exact in bounds and screen modes', () => {
    const frame: SubtitleData = {
      width: 640,
      height: 360,
      compositionData: [
        { x: 20, y: 30, pixelData: makePatternImageData(100, 40, 2) },
        { x: 200, y: 250, pixelData: makePatternImageData(120, 50, 3) }
      ]
    }
    assertBitExact(frame, 'bounds')
    assertBitExact(frame, 'screen')
  })

  test('multiple overlapping semi-transparent compositions are bit-exact (maxDiff === 0)', () => {
    const frame: SubtitleData = {
      width: 400,
      height: 300,
      compositionData: [
        { x: 20, y: 20, pixelData: makePatternImageData(120, 80, 10) },
        { x: 60, y: 40, pixelData: makePatternImageData(120, 80, 20) },
        { x: 90, y: 50, pixelData: makePatternImageData(80, 60, 30) }
      ]
    }
    assertBitExact(frame, 'bounds')
    assertBitExact(frame, 'screen')
  })

  test('handles negative coordinates, partial clipping, and completely out-of-bounds compositions', () => {
    const frame: SubtitleData = {
      width: 100,
      height: 80,
      compositionData: [
        { x: -10, y: -5, pixelData: makePatternImageData(40, 30, 41) },
        { x: 80, y: 60, pixelData: makePatternImageData(40, 40, 42) },
        { x: 500, y: 500, pixelData: makePatternImageData(10, 10, 43) },
        { x: 10, y: 10, pixelData: makePatternImageData(50, 40, 44) }
      ]
    }
    assertBitExact(frame, 'screen')
    // Also test negative coords in bounds mode with overlapping region
    const negBounds: SubtitleData = {
      width: 100,
      height: 80,
      compositionData: [
        { x: -10, y: -5, pixelData: makePatternImageData(30, 25, 51) },
        { x: 5, y: 5, pixelData: makePatternImageData(30, 25, 52) }
      ]
    }
    assertBitExact(negBounds, 'bounds')
  })

  test('handles unaligned Uint8ClampedArray byteOffset fallback bit-exactly', () => {
    const backing = new ArrayBuffer(2 + 16 * 16 * 4)
    const unaligned = new Uint8ClampedArray(backing, 2, 16 * 16 * 4)
    unaligned.set(makePatternImageData(16, 16, 99).data)
    const fakeImageData = { data: unaligned, width: 16, height: 16 } as unknown as ImageData
    const frame: SubtitleData = {
      width: 64,
      height: 64,
      compositionData: [
        { x: 4, y: 4, pixelData: fakeImageData },
        { x: 10, y: 10, pixelData: fakeImageData }
      ]
    }
    assertBitExact(frame, 'bounds')
    assertBitExact(frame, 'screen')
  })
})
