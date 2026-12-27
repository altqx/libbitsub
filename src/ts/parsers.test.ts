import { beforeAll, describe, expect, spyOn, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

import { encodeDvb, encodePgs, initEncodeWasm, transcodeSubtitles } from '../encode/index'
import { ensureImageDataPolyfill } from './compatibility/imagedata-polyfill'
import { DvbParser, PgsParser, UnifiedSubtitleParser, VobSubParserLowLevel, openSubtitles } from './parsers'
import { initWasm } from './wasm'

const testfilesDir = join(import.meta.dir, '..', 'testfiles')
const vobIdx = readFileSync(join(testfilesDir, 'vobsub.idx'), 'utf8')
const vobSub = new Uint8Array(readFileSync(join(testfilesDir, 'vobsub.sub')))
const vobMks = new Uint8Array(readFileSync(join(testfilesDir, 'vobsub.mks')))

let pgsBytes: Uint8Array
let dvbBytes: Uint8Array

function pgsEndDisplaySet(pts90k: number): Uint8Array {
  return new Uint8Array([
    0x50,
    0x47,
    (pts90k >>> 24) & 0xff,
    (pts90k >>> 16) & 0xff,
    (pts90k >>> 8) & 0xff,
    pts90k & 0xff,
    0,
    0,
    0,
    0,
    0x80,
    0,
    0
  ])
}

function dvbSegment(type: number, data: number[]): number[] {
  return [0x0f, type, 0, 1, (data.length >>> 8) & 0xff, data.length & 0xff, ...data]
}

function dvbClearCue(pts90k: number): Uint8Array {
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

beforeAll(async () => {
  ensureImageDataPolyfill()

  await initWasm()
  await initEncodeWasm()

  const region1 = {
    width: 32,
    height: 16,
    indices: new Uint8Array(32 * 16).fill(1),
    palette: [
      [0, 0, 0, 0],
      [255, 255, 255, 255]
    ] as const
  }
  const region2 = {
    width: 40,
    height: 20,
    indices: new Uint8Array(40 * 20).fill(1),
    palette: [
      [0, 0, 0, 0],
      [255, 220, 100, 255]
    ] as const
  }
  pgsBytes = await encodePgs(
    [
      { startMs: 1000, endMs: 3000, regions: [{ x: 100, y: 400, ...region1 }] },
      { startMs: 4000, endMs: 6000, regions: [{ x: 120, y: 410, ...region2 }] }
    ],
    { screenWidth: 1280, screenHeight: 720 }
  )

  dvbBytes = await encodeDvb(
    [
      { startMs: 1000, endMs: 3000, regions: [{ x: 80, y: 300, ...region1 }] },
      { startMs: 4000, endMs: 6000, regions: [{ x: 96, y: 320, ...region2 }] }
    ],
    { screenWidth: 1280, screenHeight: 720, framing: 'dv' }
  )
})

describe('Parser bounded LRU frame cache & fast interval lookup', () => {
  test('UnifiedSubtitleParser caches frames and active intervals on 60Hz renderAtTimestamp', () => {
    const parser = new UnifiedSubtitleParser()
    try {
      parser.loadVobSub(vobIdx, vobSub)
      const inner = (
        parser as unknown as { renderer: { renderAtIndex: () => unknown; findIndexAtTimestamp: () => number } }
      ).renderer
      const renderSpy = spyOn(inner, 'renderAtIndex')
      const findSpy = spyOn(inner, 'findIndexAtTimestamp')

      const startSec = parser.getTimestamps()[0] / 1000 + 0.05
      const first = parser.renderAtTimestamp(startSec)
      expect(first).toBeDefined()

      for (let tick = 1; tick < 180; tick += 1) {
        const frame = parser.renderAtTimestamp(startSec + tick * 0.001)
        expect(frame).toBe(first)
      }

      expect(renderSpy).toHaveBeenCalledTimes(1)
      expect(findSpy).toHaveBeenCalledTimes(1)

      parser.clearCache()
      const afterClear = parser.renderAtTimestamp(startSec)
      expect(afterClear).toBeDefined()
      expect(afterClear).not.toBe(first)
      expect(renderSpy).toHaveBeenCalledTimes(2)
      expect(findSpy).toHaveBeenCalledTimes(2)
    } finally {
      parser.dispose()
    }
  })

  test('UnifiedSubtitleParser invalidates cache on loadPgs / loadDvb / loadVobSub / loadVobSubMks / loadVobSubOnly', () => {
    const parser = new UnifiedSubtitleParser()
    try {
      parser.loadPgs(pgsBytes)
      const fPgs = parser.renderAtIndex(0)
      expect(fPgs).toBeDefined()
      expect(parser.renderAtIndex(0)).toBe(fPgs)

      parser.loadDvb(dvbBytes)
      const fDvb = parser.renderAtIndex(0)
      expect(fDvb).toBeDefined()
      expect(fDvb).not.toBe(fPgs)

      parser.loadVobSub(vobIdx, vobSub)
      const fVob = parser.renderAtIndex(0)
      expect(fVob).toBeDefined()
      expect(fVob).not.toBe(fDvb)

      parser.loadVobSubMks(vobMks)
      const fMks = parser.renderAtIndex(0)
      expect(fMks).toBeDefined()
      expect(fMks).not.toBe(fVob)

      parser.loadVobSubOnly(vobSub)
      const fSubOnly = parser.renderAtIndex(0)
      expect(fSubOnly).toBeDefined()
      expect(fSubOnly).not.toBe(fMks)
    } finally {
      parser.dispose()
    }
  })

  for (const { name, create, getBytes, makeClearPacket } of [
    {
      name: 'PgsParser',
      create: () => new PgsParser(),
      getBytes: () => pgsBytes,
      makeClearPacket: () => pgsEndDisplaySet(900_000)
    },
    {
      name: 'DvbParser',
      create: () => new DvbParser(),
      getBytes: () => dvbBytes,
      makeClearPacket: () => dvbClearCue(900_000)
    }
  ]) {
    test(`${name} caches frames and invalidates on load, feed, finishFeed, reset, clearCache`, () => {
      const parser = create()
      const bytes = getBytes()
      try {
        parser.load(bytes)
        const inner = (
          parser as unknown as { parser: { renderAtIndex: () => unknown; findIndexAtTimestamp: () => number } }
        ).parser
        const renderSpy = spyOn(inner, 'renderAtIndex')
        const findSpy = spyOn(inner, 'findIndexAtTimestamp')

        const f1 = parser.renderAtTimestamp(1.5)
        expect(f1).toBeDefined()
        for (let i = 0; i < 30; i += 1) {
          expect(parser.renderAtTimestamp(1.5 + i * 0.01)).toBe(f1)
        }
        expect(renderSpy).toHaveBeenCalledTimes(1)
        expect(findSpy).toHaveBeenCalledTimes(1)

        parser.clearCache()
        const afterClear = parser.renderAtIndex(0)
        expect(afterClear).toBeDefined()
        expect(afterClear).not.toBe(f1)
        expect(renderSpy).toHaveBeenCalledTimes(2)

        parser.load(bytes)
        const afterReload = parser.renderAtIndex(0)
        expect(afterReload).toBeDefined()
        expect(afterReload).not.toBe(afterClear)
        expect(renderSpy).toHaveBeenCalledTimes(3)

        parser.reset()
        expect(parser.count).toBe(0)
        expect(parser.renderAtIndex(0)).toBeUndefined()

        parser.feed(bytes)
        const fFeed = parser.renderAtIndex(0)
        expect(fFeed).toBeDefined()
        parser.feed(makeClearPacket())
        const afterFeedClear = parser.renderAtIndex(0)
        expect(afterFeedClear).toBeDefined()
        expect(afterFeedClear).not.toBe(fFeed)

        const fBeforeFinish = parser.renderAtIndex(0)
        expect(fBeforeFinish).toBeDefined()
        parser.finishFeed()
        const afterFinish = parser.renderAtIndex(0)
        expect(afterFinish).toBeDefined()
        expect(afterFinish).not.toBe(fBeforeFinish)
      } finally {
        parser.dispose()
      }
    })
  }

  test('VobSubParserLowLevel invalidates cache on setDebandEnabled/Threshold/Range, attachSubData, and loaders', () => {
    const parser = new VobSubParserLowLevel()
    try {
      parser.loadFromIdx(vobIdx)
      expect(parser.renderAtIndex(0)).toBeUndefined()

      parser.attachSubData(vobSub)
      const f1 = parser.renderAtIndex(0)
      expect(f1).toBeDefined()
      expect(parser.renderAtIndex(0)).toBe(f1)

      parser.setDebandEnabled(false)
      const f2 = parser.renderAtIndex(0)
      expect(f2).toBeDefined()
      expect(f2).not.toBe(f1)

      parser.setDebandThreshold(32)
      const f3 = parser.renderAtIndex(0)
      expect(f3).toBeDefined()
      expect(f3).not.toBe(f2)

      parser.setDebandRange(8)
      const f4 = parser.renderAtIndex(0)
      expect(f4).toBeDefined()
      expect(f4).not.toBe(f3)

      parser.clearCache()
      const f5 = parser.renderAtIndex(0)
      expect(f5).toBeDefined()
      expect(f5).not.toBe(f4)

      parser.loadFromData(vobIdx, vobSub)
      const fData = parser.renderAtIndex(0)
      expect(fData).toBeDefined()
      expect(fData).not.toBe(f5)

      parser.loadFromMks(vobMks)
      const fMks = parser.renderAtIndex(0)
      expect(fMks).toBeDefined()
      expect(fMks).not.toBe(fData)

      parser.loadFromSubOnly(vobSub)
      const fSubOnly = parser.renderAtIndex(0)
      expect(fSubOnly).toBeDefined()
      expect(fSubOnly).not.toBe(fMks)

      parser.loadFromIdx(vobIdx)
      expect(parser.renderAtIndex(0)).toBeUndefined()
    } finally {
      parser.dispose()
    }
  })

  test('getLastRenderIssue stays accurate across alternating cached empty and valid cues', () => {
    const parser = new PgsParser()
    try {
      parser.load(pgsBytes)
      expect(parser.renderAtIndex(0)).toBeDefined()
      expect(parser.getLastRenderIssue()).toBeNull()

      expect(parser.renderAtIndex(1)).toBeUndefined()
      expect(parser.getLastRenderIssue()).toBe('EMPTY_CUE')

      expect(parser.renderAtIndex(0)).toBeDefined()
      expect(parser.getLastRenderIssue()).toBeNull()

      expect(parser.renderAtIndex(1)).toBeUndefined()
      expect(parser.getLastRenderIssue()).toBe('EMPTY_CUE')
    } finally {
      parser.dispose()
    }
  })
})

describe('Header-level getCueMetadata fast path & transcodeSubtitles single-decode', () => {
  test('getCueMetadata({ includeBounds: false }) avoids pixel decode and does not poison full getCueMetadata', () => {
    const parser = new UnifiedSubtitleParser()
    try {
      parser.loadPgs(pgsBytes)
      const inner = (parser as unknown as { renderer: { renderAtIndex: () => unknown } }).renderer
      const renderSpy = spyOn(inner, 'renderAtIndex')

      const fastMeta = parser.getCueMetadata(0, { includeBounds: false })
      expect(fastMeta).not.toBeNull()
      expect(fastMeta?.startTime).toBe(1000)
      expect(fastMeta?.endTime).toBe(3000)
      expect(fastMeta?.duration).toBe(2000)
      expect(fastMeta?.compositionCount).toBe(1)
      expect(fastMeta?.bounds).toBeNull()
      expect(renderSpy).toHaveBeenCalledTimes(0)

      const fullMeta = parser.getCueMetadata(0)
      expect(fullMeta?.bounds).toEqual({ x: 100, y: 400, width: 32, height: 16 })
      expect(renderSpy).toHaveBeenCalledTimes(1)

      const frame = parser.renderAtIndex(0)
      expect(frame).toBeDefined()
      expect(renderSpy).toHaveBeenCalledTimes(1)
    } finally {
      parser.dispose()
    }
  })

  test('transcodeSubtitles(openedSubtitles) decodes each cue at most once', async () => {
    const opened = await openSubtitles({ data: pgsBytes, fileName: 'sample.sup' })
    try {
      const renderSpy = spyOn(opened, 'renderAtIndex')
      const metaSpy = spyOn(opened, 'getCueMetadata')

      const out = await transcodeSubtitles(opened, 'pgs')
      expect(out.byteLength).toBeGreaterThan(0)
      expect(metaSpy).toHaveBeenCalledTimes(0)
      expect(renderSpy).toHaveBeenCalledTimes(opened.metadata.cueCount)
    } finally {
      opened.dispose()
    }
  })
})
