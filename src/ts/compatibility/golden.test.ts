import { describe, expect, test } from 'bun:test'

import { renderFrameData } from '../frame-export'
import type { SubtitleCompositionData, SubtitleData } from '../types'
import { ensureImageDataPolyfill } from './imagedata-polyfill'
import { assertPixelsMatch, fingerprintRgba, samplePixel, type RgbaPixels } from './pixels'

ensureImageDataPolyfill()

function solidComposition(
  width: number,
  height: number,
  x: number,
  y: number,
  rgba: [number, number, number, number]
): SubtitleCompositionData {
  const data = new Uint8ClampedArray(width * height * 4)
  for (let i = 0; i < data.length; i += 4) {
    data[i] = rgba[0]
    data[i + 1] = rgba[1]
    data[i + 2] = rgba[2]
    data[i + 3] = rgba[3]
  }
  return {
    x,
    y,
    pixelData: new ImageData(data, width, height)
  }
}

function renderScreen(frame: SubtitleData): RgbaPixels {
  const rendered = renderFrameData(frame, { crop: 'screen' })
  if (!rendered) {
    throw new Error('Expected screen-cropped renderFrameData to return pixels')
  }
  return rendered.imageData
}

describe('pixel-level golden images (software compositor)', () => {
  test('solid red composition matches golden fingerprint and samples', () => {
    const frame: SubtitleData = {
      width: 32,
      height: 16,
      compositionData: [solidComposition(8, 4, 4, 2, [255, 0, 0, 255])]
    }

    const pixels = renderScreen(frame)
    expect(pixels.width).toBe(32)
    expect(pixels.height).toBe(16)

    expect(samplePixel(pixels, 0, 0)).toEqual([0, 0, 0, 0])
    expect(samplePixel(pixels, 4, 2)).toEqual([255, 0, 0, 255])
    expect(samplePixel(pixels, 11, 5)).toEqual([255, 0, 0, 255])

    expect(fingerprintRgba(pixels.data)).toBe('35408985')
  })

  test('overlapping semi-transparent compositions blend source-over', () => {
    const frame: SubtitleData = {
      width: 10,
      height: 4,
      compositionData: [
        solidComposition(6, 4, 0, 0, [255, 0, 0, 128]),
        solidComposition(6, 4, 2, 0, [0, 0, 255, 128])
      ]
    }

    const pixels = renderScreen(frame)
    const expected = new Uint8ClampedArray(10 * 4 * 4)
    for (let y = 0; y < 4; y += 1) {
      for (let x = 0; x < 10; x += 1) {
        const i = (y * 10 + x) * 4
        const rgba: [number, number, number, number] =
          x < 2 ? [255, 0, 0, 128] : x < 6 ? [85, 0, 170, 192] : x < 8 ? [0, 0, 255, 128] : [0, 0, 0, 0]
        expected[i] = rgba[0]
        expected[i + 1] = rgba[1]
        expected[i + 2] = rgba[2]
        expected[i + 3] = rgba[3]
      }
    }

    assertPixelsMatch(pixels, { data: expected, width: 10, height: 4 }, { label: 'overlapping source-over blend' })
    expect(samplePixel(pixels, 0, 0)).toEqual([255, 0, 0, 128])
    expect(samplePixel(pixels, 3, 2)).toEqual([85, 0, 170, 192])
    expect(samplePixel(pixels, 7, 1)).toEqual([0, 0, 255, 128])
    expect(samplePixel(pixels, 9, 3)).toEqual([0, 0, 0, 0])
  })

  test('empty composition yields fully transparent screen crop', () => {
    const frame: SubtitleData = {
      width: 16,
      height: 8,
      compositionData: []
    }
    const pixels = renderScreen(frame)
    expect(pixels.width).toBe(16)
    expect(pixels.height).toBe(8)
    for (let i = 0; i < pixels.data.length; i += 1) {
      expect(pixels.data[i]).toBe(0)
    }
  })
})
