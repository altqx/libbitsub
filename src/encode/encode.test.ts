import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { existsSync, readFileSync } from 'node:fs'
import * as decodeWasm from '../../pkg/libbitsub'
import type { OpenedSubtitles, SubtitleData } from '../ts/types'
import {
  DvbEncoder,
  MksEncoder,
  PgsEncoder,
  SubtitleEncoderWorker,
  TextSubtitleEngine,
  VobSubEncoder,
  disposeSharedEncodeWorker,
  encodeDvb,
  encodeDvbRawPackets,
  encodePgs,
  encodeTextToDvb,
  encodeTextToMks,
  encodeTextToPgs,
  encodeTextToVobSub,
  encodeVobSub,
  encodeVobSubMks,
  encodeVobSubMksMulti,
  encodeVobSubRawTrack,
  getCompiledEncodeWasmModule,
  getEncodeWasm,
  getEncodeWasmGlueUrl,
  getEncodeWasmUrl,
  initEncodeWasm,
  isEncodeWasmInitialized,
  isEncodeWorkerAvailable,
  parseColorToRgbaU32,
  transcodeSubtitles,
  type EncodeCueInput,
  type EncodeProgressEvent
} from './index'

const repoRoot = new URL('../../', import.meta.url)

function solidRgba(w: number, h: number, r: number, g: number, b: number, a = 255): Uint8Array {
  const buf = new Uint8Array(w * h * 4)
  for (let i = 0; i < w * h; i++) {
    buf[i * 4] = r
    buf[i * 4 + 1] = g
    buf[i * 4 + 2] = b
    buf[i * 4 + 3] = a
  }
  return buf
}

function findSystemFont(): Uint8Array | null {
  const candidates = [
    '/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf',
    '/usr/share/fonts/TTF/DejaVuSans.ttf',
    '/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf',
    '/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf',
    '/usr/share/fonts/liberation/LiberationSans-Regular.ttf',
    '/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf',
    '/usr/share/fonts/noto/NotoSans-Regular.ttf',
    '/usr/share/fonts/gnu-free/FreeSans.ttf',
    '/usr/share/fonts/truetype/freefont/FreeSans.ttf',
    '/System/Library/Fonts/Supplemental/Arial.ttf',
    '/System/Library/Fonts/Helvetica.ttc',
    '/System/Library/Fonts/SFNS.ttf',
    '/Library/Fonts/Arial.ttf',
    'C:\\Windows\\Fonts\\arial.ttf',
    'C:\\Windows\\Fonts\\segoeui.ttf',
    'C:\\Windows\\Fonts\\tahoma.ttf'
  ]
  for (const path of candidates) {
    if (existsSync(path)) {
      const buf = readFileSync(path)
      return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength)
    }
  }
  return null
}

const systemFont = findSystemFont()

beforeAll(async () => {
  await initEncodeWasm()
  const decodeWasmBytes = readFileSync(new URL('pkg/libbitsub_bg.wasm', repoRoot))
  decodeWasm.initSync({ module: decodeWasmBytes })
})

afterAll(() => {
  disposeSharedEncodeWorker()
})

describe('libbitsub/encode WASM initialization', () => {
  test('initializes cleanly and exposes URLs and module', async () => {
    expect(isEncodeWasmInitialized()).toBe(true)
    expect(getEncodeWasm()).toBeDefined()
    expect(getCompiledEncodeWasmModule()).toBeInstanceOf(WebAssembly.Module)
    expect(getEncodeWasmUrl()).toEndWith('/pkg-encode/libbitsub_encode_bg.wasm')
    expect(getEncodeWasmGlueUrl()).toEndWith('/pkg-encode/libbitsub_encode.js')
    await initEncodeWasm()
    expect(isEncodeWasmInitialized()).toBe(true)
  })

  test('parseColorToRgbaU32 parses tuples and hex strings', () => {
    expect(parseColorToRgbaU32([255, 128, 0, 200])).toBe(0xff8000c8)
    expect(parseColorToRgbaU32('#ff8000')).toBe(0xff8000ff)
    expect(parseColorToRgbaU32('#ff800080')).toBe(0xff800080)
    expect(parseColorToRgbaU32('#0f8')).toBe(0x00ff88ff)
    expect(() => parseColorToRgbaU32('not-a-color')).toThrow()
  })
})

describe('PGS encoding & decode round-trip', () => {
  test('one-shot encodePgs with RGBA + indexed regions + fade round-trips through PgsParser', async () => {
    const rgba1 = solidRgba(64, 24, 255, 255, 255, 255)
    const indices = new Uint8Array(16 * 16).fill(1)
    const palette: Array<[number, number, number, number]> = [
      [0, 0, 0, 0],
      [255, 220, 0, 255]
    ]

    const cues: EncodeCueInput[] = [
      {
        startMs: 1000,
        endMs: 3000,
        forced: true,
        fade: { fadeInMs: 200, fadeOutMs: 200 },
        regions: [{ x: 100, y: 800, width: 64, height: 24, rgba: rgba1 }]
      },
      {
        startMs: 4000,
        endMs: 6000,
        regions: [{ x: 200, y: 850, width: 16, height: 16, indices, palette }]
      }
    ]

    const sup = await encodePgs(cues, {
      screenWidth: 1920,
      screenHeight: 1080,
      frameRate: 23.976,
      colorMatrix: 'bt601-full',
      strictBluray: true
    })

    expect(sup.byteLength).toBeGreaterThan(100)
    expect(sup[0]).toBe(0x50)
    expect(sup[1]).toBe(0x47)

    const parser = new decodeWasm.PgsParser()
    try {
      const count = parser.parse(sup)
      expect(count).toBeGreaterThanOrEqual(4)
      expect(parser.screenWidth).toBe(1920)
      expect(parser.screenHeight).toBe(1080)

      const idx2 = parser.findIndexAtTimestamp(4500)
      expect(idx2).toBeGreaterThanOrEqual(0)
      const frame = parser.renderAtIndex(idx2)
      expect(frame).toBeDefined()
      expect(frame!.compositionCount).toBe(1)
      const comp = frame!.getComposition(0)!
      expect(comp.x).toBe(200)
      expect(comp.y).toBe(850)
      expect(comp.width).toBe(16)
      expect(comp.height).toBe(16)
      const decodedRgba = comp.getRgba()
      expect(decodedRgba[0]).toBeGreaterThan(240)
      expect(decodedRgba[1]).toBeGreaterThan(205)
      expect(decodedRgba[2]).toBeLessThan(20)
      expect(decodedRgba[3]).toBe(255)
      comp.free()
      frame!.free()
    } finally {
      parser.free()
    }
  })

  test('stateful PgsEncoder supports incremental encodeCue streaming', () => {
    const encoder = new PgsEncoder({ screenWidth: 1280, screenHeight: 720, frameRate: 25 })
    try {
      const chunk1 = encoder.encodeCue({
        startMs: 500,
        endMs: 1500,
        regions: [{ x: 40, y: 500, width: 32, height: 16, rgba: solidRgba(32, 16, 0, 255, 128, 255) }]
      })
      const chunk2 = encoder.encodeCue({
        startMs: 2000,
        endMs: 3000,
        regions: [{ x: 60, y: 520, width: 32, height: 16, rgba: solidRgba(32, 16, 255, 64, 64, 255) }]
      })

      expect(chunk1.byteLength).toBeGreaterThan(30)
      expect(chunk2.byteLength).toBeGreaterThan(30)

      const combined = new Uint8Array(chunk1.byteLength + chunk2.byteLength)
      combined.set(chunk1, 0)
      combined.set(chunk2, chunk1.byteLength)

      const parser = new decodeWasm.PgsParser()
      try {
        parser.parse(combined)
        expect(parser.screenWidth).toBe(1280)
        expect(parser.screenHeight).toBe(720)
        expect(parser.findIndexAtTimestamp(1000)).toBeGreaterThanOrEqual(0)
        expect(parser.findIndexAtTimestamp(2500)).toBeGreaterThanOrEqual(0)
      } finally {
        parser.free()
      }
    } finally {
      encoder.dispose()
    }
  })

  test('reject-overlaps timeline mode throws on overlapping cues', async () => {
    const r = solidRgba(16, 16, 255, 255, 255, 255)
    await expect(
      encodePgs(
        [
          { startMs: 1000, endMs: 4000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba: r }] },
          { startMs: 2000, endMs: 5000, regions: [{ x: 40, y: 10, width: 16, height: 16, rgba: r }] }
        ],
        { screenWidth: 640, screenHeight: 360, timelineMode: 'reject-overlaps' }
      )
    ).rejects.toThrow(/overlap/i)
  })
})

describe('VobSub & MKS encoding & decode round-trip', () => {
  test('encodeVobSub + CHG_COLCON preserves >4 colors through VobSubParser', async () => {
    const w = 24
    const h = 16
    const topColors = [
      [255, 0, 0, 255],
      [0, 255, 0, 255],
      [0, 0, 255, 255]
    ]
    const botColors = [
      [255, 255, 0, 255],
      [0, 255, 255, 255],
      [255, 0, 255, 255]
    ]
    const rgba = new Uint8Array(w * h * 4)
    for (let y = 0; y < h; y++) {
      const rowPal = y < 8 ? topColors : botColors
      for (let x = 0; x < w; x++) {
        const c = rowPal[Math.floor(x / 8) % 3]
        const off = (y * w + x) * 4
        rgba[off] = c[0]
        rgba[off + 1] = c[1]
        rgba[off + 2] = c[2]
        rgba[off + 3] = c[3]
      }
    }

    const encoded = await encodeVobSub(
      [{ startMs: 1000, endMs: 3500, regions: [{ x: 40, y: 360, width: w, height: h, rgba }] }],
      { screenWidth: 720, screenHeight: 480, language: 'en', allowChgColcon: true }
    )

    expect(encoded.idx).toContain('# VobSub index file, v7')
    expect(encoded.idx).toContain('size: 720x480')
    expect(encoded.sub.byteLength % 2048).toBe(0)
    expect(encoded.palette.byteLength).toBe(48)

    const parser = new decodeWasm.VobSubParser()
    try {
      parser.setDebandEnabled(false)
      parser.loadFromData(encoded.idx, encoded.sub)
      expect(parser.count).toBe(1)
      expect(parser.screenWidth).toBe(720)
      expect(parser.screenHeight).toBe(480)
      const frame = parser.renderAtIndex(0)!
      expect(frame.x).toBe(40)
      expect(frame.y).toBe(360)
      expect(frame.width).toBe(w)
      expect(frame.height).toBe(h)
      const decoded = frame.getRgba()
      const distinct = new Set<string>()
      for (let i = 0; i < decoded.length; i += 4) {
        distinct.add(`${decoded[i]},${decoded[i + 1]},${decoded[i + 2]},${decoded[i + 3]}`)
      }
      expect(distinct.size).toBe(6)
      expect(decoded).toEqual(rgba)
      frame.free()
    } finally {
      parser.free()
    }
  })

  test('encodeVobSubRawTrack and stateful VobSubEncoder produce valid SPU packets', async () => {
    const raw = await encodeVobSubRawTrack(
      [
        {
          startMs: 500,
          endMs: 2500,
          forced: true,
          regions: [{ x: 10, y: 20, width: 16, height: 8, rgba: solidRgba(16, 8, 255, 255, 255, 255) }]
        }
      ],
      { screenWidth: 720, screenHeight: 480, language: 'ja' }
    )

    expect(raw.language).toBe('ja')
    expect(raw.codecPrivate).toContain('size: 720x480')
    expect(raw.codecPrivate).toContain('palette:')
    expect(raw.palette.byteLength).toBe(48)
    expect(raw.packets.length).toBe(1)
    expect(raw.packets[0].startMs).toBe(500)
    expect(raw.packets[0].durationMs).toBe(2000)
    expect(raw.packets[0].forced).toBe(true)
    expect(raw.packets[0].spu.byteLength).toBeGreaterThan(16)

    const enc = new VobSubEncoder({ screenWidth: 720, screenHeight: 480 })
    enc.addCue({
      startMs: 100,
      endMs: 900,
      regions: [{ x: 8, y: 8, width: 16, height: 8, rgba: solidRgba(16, 8, 255, 0, 0, 255) }]
    })
    const out = enc.finish()
    expect(out.sub.byteLength).toBe(2048)
  })

  test('encodeVobSubMks & multi-track encodeVobSubMksMulti + MksEncoder round-trip through VobSubParser', async () => {
    const rgba1 = solidRgba(32, 16, 255, 255, 255, 255)
    const rgba2 = solidRgba(24, 12, 0, 220, 255, 255)

    const mks = await encodeVobSubMksMulti(
      [
        {
          cues: [
            { startMs: 1000, endMs: 3000, regions: [{ x: 80, y: 360, width: 32, height: 16, rgba: rgba1 }] },
            { startMs: 45000, endMs: 48000, regions: [{ x: 120, y: 380, width: 24, height: 12, rgba: rgba2 }] }
          ],
          options: { screenWidth: 720, screenHeight: 480, language: 'en' },
          trackName: 'English Main',
          languageBcp47: 'en-US',
          isDefault: true,
          compression: 'zlib'
        },
        {
          cues: [{ startMs: 2000, endMs: 4000, regions: [{ x: 100, y: 390, width: 24, height: 12, rgba: rgba2 }] }],
          options: { screenWidth: 720, screenHeight: 480, language: 'ja' },
          trackName: 'Japanese',
          languageBcp47: 'ja',
          isDefault: false,
          compression: 'none'
        }
      ],
      { muxingApp: 'libbitsub-test', writingApp: 'libbitsub-test' }
    )

    expect(Array.from(mks.slice(0, 4))).toEqual([0x1a, 0x45, 0xdf, 0xa3])

    const parser = new decodeWasm.VobSubParser()
    try {
      parser.setDebandEnabled(false)
      parser.loadFromMks(mks)
      expect(parser.count).toBe(2)
      expect(parser.language).toBe('en-US')
      expect(parser.trackId).toBe('English Main')
      expect(parser.getCueStartTime(0)).toBe(1000)
      expect(parser.getCueStartTime(1)).toBe(45000)
      const f0 = parser.renderAtIndex(0)!
      expect(f0.getRgba()).toEqual(rgba1)
      f0.free()
    } finally {
      parser.free()
    }

    const singleMks = await encodeVobSubMks(
      [
        {
          startMs: 500,
          endMs: 2000,
          regions: [{ x: 10, y: 10, width: 16, height: 8, rgba: solidRgba(16, 8, 255, 255, 0, 255) }]
        }
      ],
      { screenWidth: 720, screenHeight: 480, compression: 'none' }
    )
    expect(Array.from(singleMks.slice(0, 4))).toEqual([0x1a, 0x45, 0xdf, 0xa3])

    const statefulMks = new MksEncoder()
      .addTrack({
        cues: [
          {
            startMs: 1000,
            endMs: 2000,
            regions: [{ x: 16, y: 16, width: 16, height: 8, rgba: solidRgba(16, 8, 255, 255, 255, 255) }]
          }
        ],
        options: { screenWidth: 720, screenHeight: 480 },
        isDefault: true
      })
      .finish()
    expect(Array.from(statefulMks.slice(0, 4))).toEqual([0x1a, 0x45, 0xdf, 0xa3])
  })
})

describe('DVB-SUB encoding & decode round-trip', () => {
  test('encodeDvb supports 2/4/8-bit depths and PES/DV framings with DvbParser round-trip', async () => {
    const rgba = solidRgba(40, 16, 255, 255, 255, 255)
    const cues: EncodeCueInput[] = [
      { startMs: 1000, endMs: 3000, regions: [{ x: 100, y: 900, width: 40, height: 16, rgba }] }
    ]

    for (const bitDepth of [2, 4, 8] as const) {
      for (const framing of ['pes', 'dv'] as const) {
        const bytes = await encodeDvb(cues, {
          screenWidth: 1920,
          screenHeight: 1080,
          bitDepth,
          framing,
          colorMatrix: 'bt601-full'
        })
        if (framing === 'pes') {
          expect(Array.from(bytes.slice(0, 4))).toEqual([0x00, 0x00, 0x01, 0xbd])
        } else {
          expect(Array.from(bytes.slice(0, 2))).toEqual([0x44, 0x56])
        }

        const parser = new decodeWasm.DvbParser()
        try {
          const count = parser.parse(bytes)
          expect(count).toBeGreaterThanOrEqual(1)
          expect(parser.screenWidth).toBe(1920)
          expect(parser.screenHeight).toBe(1080)
          const idx = parser.findIndexAtTimestamp(1500)
          expect(idx).toBeGreaterThanOrEqual(0)
          const frame = parser.renderAtIndex(idx)!
          expect(frame.compositionCount).toBe(1)
          const comp = frame.getComposition(0)!
          expect(comp.x).toBe(100)
          expect(comp.y).toBe(900)
          expect(comp.width).toBe(40)
          expect(comp.height).toBe(16)
          const decoded = comp.getRgba()
          expect(decoded[0]).toBeGreaterThan(240)
          expect(decoded[1]).toBeGreaterThan(240)
          expect(decoded[2]).toBeGreaterThan(240)
          expect(decoded[3]).toBe(255)
          comp.free()
          frame.free()
        } finally {
          parser.free()
        }
      }
    }
  })

  test('encodeDvbRawPackets & stateful DvbEncoder incremental encodeCue work cleanly', async () => {
    const packets = await encodeDvbRawPackets(
      [
        {
          startMs: 1000,
          endMs: 2500,
          regions: [{ x: 64, y: 400, width: 32, height: 16, rgba: solidRgba(32, 16, 0, 255, 0, 255) }]
        }
      ],
      { screenWidth: 720, screenHeight: 576, bitDepth: 4 }
    )

    expect(packets.length).toBe(2)
    expect(packets[0].ptsMs).toBe(1000)
    expect(packets[1].ptsMs).toBe(2500)
    expect(packets[0].payload[0]).toBe(0x20)
    expect(packets[0].payload[1]).toBe(0x00)
    expect(packets[0].payload[packets[0].payload.length - 1]).toBe(0xff)
    expect(packets[0].segmentsOnly[0]).toBe(0x0f)

    const enc = new DvbEncoder({ screenWidth: 1280, screenHeight: 720, framing: 'pes' })
    try {
      const chunk = enc.encodeCue({
        startMs: 500,
        endMs: 1800,
        regions: [{ x: 32, y: 500, width: 24, height: 12, rgba: solidRgba(24, 12, 255, 128, 0, 255) }]
      })
      const parser = new decodeWasm.DvbParser()
      try {
        expect(parser.parse(chunk)).toBeGreaterThanOrEqual(1)
      } finally {
        parser.free()
      }
    } finally {
      enc.dispose()
    }
  })
})

describe('Text & Full ASS rasterization engine', () => {
  const vectorAss = `[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,24,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,0,7,0,0,0,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an7\\pos(40,40)\\bord0\\shad0\\c&H0000FF&\\p1}m 0 0 l 60 0 60 30 0 30{\\p0}
`

  test('ASS \\p1 vector drawing renders and encodes to PGS/VobSub/MKS/DVB without any font', async () => {
    const engine = new TextSubtitleEngine()
    try {
      expect(engine.fontCount).toBe(0)
      const rendered = engine.renderText(vectorAss, 'ass', { screenWidth: 640, screenHeight: 360 })
      expect(rendered.length).toBe(1)
      expect(rendered[0].startMs).toBe(1000)
      expect(rendered[0].endMs).toBe(3000)
      expect(rendered[0].regions.length).toBe(1)
      expect(rendered[0].regions[0].width).toBeGreaterThanOrEqual(58)
      expect(rendered[0].regions[0].height).toBeGreaterThanOrEqual(28)
    } finally {
      engine.dispose()
    }

    const [sup, vobsub, mks, dvb] = await Promise.all([
      encodeTextToPgs(vectorAss, { format: 'ass', pgs: { screenWidth: 640, screenHeight: 360 } }),
      encodeTextToVobSub(vectorAss, { format: 'ass', vobsub: { screenWidth: 640, screenHeight: 360 } }),
      encodeTextToMks(vectorAss, {
        format: 'ass',
        vobsub: { screenWidth: 640, screenHeight: 360 },
        trackName: 'ASS Vector'
      }),
      encodeTextToDvb(vectorAss, { format: 'ass', dvb: { screenWidth: 640, screenHeight: 360 } })
    ])

    const pgsParser = new decodeWasm.PgsParser()
    const vobParser = new decodeWasm.VobSubParser()
    const mksParser = new decodeWasm.VobSubParser()
    const dvbParser = new decodeWasm.DvbParser()
    try {
      expect(pgsParser.parse(sup)).toBeGreaterThanOrEqual(1)
      vobParser.loadFromData(vobsub.idx, vobsub.sub)
      expect(vobParser.count).toBe(1)
      mksParser.loadFromMks(mks)
      expect(mksParser.count).toBe(1)
      expect(mksParser.trackId).toBe('ASS Vector')
      expect(dvbParser.parse(dvb)).toBeGreaterThanOrEqual(1)
    } finally {
      pgsParser.free()
      vobParser.free()
      mksParser.free()
      dvbParser.free()
    }
  })

  test.skipIf(!systemFont)(
    'SRT, WebVTT, styled ASS, and programmatic plain cues encode with loaded TTF font',
    async () => {
      const font = systemFont!

      const srt = `1
00:00:01,000 --> 00:00:03,000
Hello <b>libbitsub</b>!

2
00:00:04,000 --> 00:00:06,000
<i>Second line</i>
`

      const vtt = `WEBVTT

00:00:00.500 --> 00:00:02.500
WebVTT subtitle test
`

      const styledAss = `[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Highlight,Sans,44,&H0000FFFF,&H000000FF,&H00000000,&H80000000,-1,0,0,0,100,100,0,0,1,2,1,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.50,Highlight,,0,0,0,,{\\an8\\i1\\c&H0080FF&}Styled ASS cue
`

      const engine = new TextSubtitleEngine()
      try {
        const loaded = engine.addFontData(font)
        expect(loaded).toBeGreaterThan(0)
        expect(engine.fontCount).toBe(loaded)

        const supFromSrt = engine.encodeTextToPgs(
          srt,
          'srt',
          {
            screenWidth: 1280,
            screenHeight: 720,
            defaultStyle: {
              fontSize: 42,
              primaryColor: '#ffffff',
              outlineColor: '#000000',
              outlineX: 2,
              outlineY: 2
            }
          },
          { screenWidth: 1280, screenHeight: 720 }
        )
        const pgsParser = new decodeWasm.PgsParser()
        try {
          expect(pgsParser.parse(supFromSrt)).toBeGreaterThanOrEqual(2)
          const idx = pgsParser.findIndexAtTimestamp(1500)
          expect(idx).toBeGreaterThanOrEqual(0)
          const frame = pgsParser.renderAtIndex(idx)!
          expect(frame.compositionCount).toBeGreaterThanOrEqual(1)
          frame.free()
        } finally {
          pgsParser.free()
        }

        const renderedAss = engine.renderText(styledAss, 'ass', { screenWidth: 1280, screenHeight: 720 })
        expect(renderedAss.length).toBe(1)
        expect(renderedAss[0].startMs).toBe(1000)
        expect(renderedAss[0].endMs).toBe(3500)
        expect(renderedAss[0].regions.length).toBeGreaterThanOrEqual(1)
        expect(renderedAss[0].regions[0].width).toBeGreaterThan(0)
        expect(renderedAss[0].regions[0].height).toBeGreaterThan(0)

        const vobFromAss = engine.encodeTextToVobSub(
          styledAss,
          'ass',
          { screenWidth: 720, screenHeight: 480 },
          { screenWidth: 720, screenHeight: 480, language: 'en' }
        )
        const assVobParser = new decodeWasm.VobSubParser()
        try {
          assVobParser.loadFromData(vobFromAss.idx, vobFromAss.sub)
          expect(assVobParser.count).toBe(1)
          const assFrame = assVobParser.renderAtIndex(0)!
          expect(assFrame.width).toBeGreaterThan(0)
          expect(assFrame.height).toBeGreaterThan(0)
          assFrame.free()
        } finally {
          assVobParser.free()
        }

        const plainMks = engine.encodePlainCuesToMks(
          [
            {
              startMs: 1000,
              endMs: 2500,
              text: 'Programmatic cue',
              forced: true,
              style: { fontSize: 32, primaryColor: [255, 255, 0, 255], alignment: 2 }
            }
          ],
          { screenWidth: 720, screenHeight: 480 },
          { screenWidth: 720, screenHeight: 480, language: 'en' }
        )
        const mksParser = new decodeWasm.VobSubParser()
        try {
          mksParser.loadFromMks(plainMks)
          expect(mksParser.count).toBe(1)
        } finally {
          mksParser.free()
        }
      } finally {
        engine.dispose()
      }

      const dvbFromVtt = await encodeTextToDvb(vtt, {
        format: 'vtt',
        fonts: [font],
        render: { screenWidth: 1280, screenHeight: 720 },
        dvb: { screenWidth: 1280, screenHeight: 720, bitDepth: 8 }
      })
      const dvbParser = new decodeWasm.DvbParser()
      try {
        expect(dvbParser.parse(dvbFromVtt)).toBeGreaterThanOrEqual(1)
      } finally {
        dvbParser.free()
      }
    }
  )
})

describe('Cross-format transcoding (transcodeSubtitles)', () => {
  test('transcodes across all pairs of PGS, VobSub, MKS, and DVB plus OpenedSubtitles', async () => {
    const rgba = solidRgba(40, 16, 255, 255, 255, 255)
    const baseCue: EncodeCueInput = {
      startMs: 1000,
      endMs: 3000,
      regions: [{ x: 80, y: 360, width: 40, height: 16, rgba }]
    }

    const srcPgs = await encodePgs([baseCue], { screenWidth: 720, screenHeight: 480, colorMatrix: 'bt601-full' })
    const srcVob = await encodeVobSub([baseCue], { screenWidth: 720, screenHeight: 480, language: 'fr' })
    const srcMks = await encodeVobSubMks([baseCue], { screenWidth: 720, screenHeight: 480, language: 'de' })
    const srcDvb = await encodeDvb([baseCue], { screenWidth: 720, screenHeight: 480, colorMatrix: 'bt601-full' })

    const pgsToVob = await transcodeSubtitles({ format: 'pgs', data: srcPgs }, 'vobsub', { language: 'en' })
    const pgsToMks = await transcodeSubtitles({ format: 'pgs', data: srcPgs }, 'mks', { trackName: 'From PGS' })
    const pgsToDvb = await transcodeSubtitles({ format: 'pgs', data: srcPgs }, 'dvb')

    const vobToPgs = await transcodeSubtitles({ format: 'vobsub', idxContent: srcVob.idx, subData: srcVob.sub }, 'pgs')
    const vobToMks = await transcodeSubtitles({ format: 'vobsub', idxContent: srcVob.idx, subData: srcVob.sub }, 'mks')
    const vobToDvb = await transcodeSubtitles({ format: 'vobsub', idxContent: srcVob.idx, subData: srcVob.sub }, 'dvb')

    const mksToPgs = await transcodeSubtitles({ format: 'mks', data: srcMks }, 'pgs')
    const mksToVob = await transcodeSubtitles({ format: 'mks', data: srcMks }, 'vobsub')
    const mksToDvb = await transcodeSubtitles({ format: 'mks', data: srcMks }, 'dvb')

    const dvbToPgs = await transcodeSubtitles({ format: 'dvb', data: srcDvb }, 'pgs')
    const dvbToVob = await transcodeSubtitles({ format: 'dvb', data: srcDvb }, 'vobsub')
    const dvbToMks = await transcodeSubtitles({ format: 'dvb', data: srcDvb }, 'mks')

    const verifyPgs = (bytes: Uint8Array) => {
      const p = new decodeWasm.PgsParser()
      try {
        expect(p.parse(bytes)).toBeGreaterThanOrEqual(1)
        expect(p.findIndexAtTimestamp(1500)).toBeGreaterThanOrEqual(0)
      } finally {
        p.free()
      }
    }
    const verifyVob = (v: { idx: string; sub: Uint8Array }, expectedLanguage?: string) => {
      const p = new decodeWasm.VobSubParser()
      try {
        p.loadFromData(v.idx, v.sub)
        expect(p.count).toBe(1)
        if (expectedLanguage !== undefined) {
          expect(p.language).toBe(expectedLanguage)
        }
      } finally {
        p.free()
      }
    }
    const verifyMks = (bytes: Uint8Array, expectedLanguage?: string) => {
      const p = new decodeWasm.VobSubParser()
      try {
        p.loadFromMks(bytes)
        expect(p.count).toBe(1)
        if (expectedLanguage !== undefined) {
          expect(p.language).toBe(expectedLanguage)
        }
      } finally {
        p.free()
      }
    }
    const verifyDvb = (bytes: Uint8Array) => {
      const p = new decodeWasm.DvbParser()
      try {
        expect(p.parse(bytes)).toBeGreaterThanOrEqual(1)
        expect(p.findIndexAtTimestamp(1500)).toBeGreaterThanOrEqual(0)
      } finally {
        p.free()
      }
    }

    verifyVob(pgsToVob, 'en')
    verifyMks(pgsToMks, 'eng')
    verifyDvb(pgsToDvb)
    verifyPgs(vobToPgs)
    verifyMks(vobToMks, 'fre')
    verifyDvb(vobToDvb)
    verifyPgs(mksToPgs)
    verifyVob(mksToVob, 'de')
    verifyDvb(mksToDvb)
    verifyPgs(dvbToPgs)
    verifyVob(dvbToVob, 'en')
    verifyMks(dvbToMks, 'eng')

    const fakeImageData = {
      width: 24,
      height: 12,
      data: new Uint8ClampedArray(solidRgba(24, 12, 255, 255, 255, 255))
    } as unknown as ImageData
    const subtitleData: SubtitleData = {
      width: 720,
      height: 480,
      compositionData: [{ x: 100, y: 360, pixelData: fakeImageData }]
    }
    const fakeOpened: OpenedSubtitles = {
      format: 'pgs',
      metadata: { format: 'pgs', cueCount: 1, screenWidth: 720, screenHeight: 480, language: 'en' },
      timestamps: new Float64Array([1000]),
      renderAtIndex: (i) => (i === 0 ? subtitleData : undefined),
      renderAtTimestamp: () => subtitleData,
      renderFrameDataAtIndex: () => undefined,
      renderFrameDataAtTimestamp: () => undefined,
      getCueMetadata: (i) =>
        i === 0
          ? {
              index: 0,
              format: 'pgs',
              startTime: 1000,
              endTime: 3000,
              duration: 2000,
              screenWidth: 720,
              screenHeight: 480,
              bounds: { x: 100, y: 360, width: 24, height: 12 },
              compositionCount: 1
            }
          : null,
      getLastRenderIssue: () => null,
      clearCache: () => {},
      dispose: () => {}
    }

    const fromOpened = await transcodeSubtitles(fakeOpened, 'mks')
    verifyMks(fromOpened)
  })
})

describe('Progress reporting, AbortSignal cancellation, and Web Worker fallback/offload', () => {
  test('emits monotonic onProgress events and falls back gracefully when useWorker is set in Bun', async () => {
    expect(isEncodeWorkerAvailable()).toBe(false)
    const events: EncodeProgressEvent[] = []
    const rgba = solidRgba(16, 16, 255, 255, 255, 255)
    const sup = await encodePgs(
      [
        { startMs: 1000, endMs: 2000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba }] },
        { startMs: 3000, endMs: 4000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba }] }
      ],
      {
        screenWidth: 640,
        screenHeight: 360,
        useWorker: true,
        onProgress: (e) => events.push(e)
      }
    )

    expect(sup.byteLength).toBeGreaterThan(0)
    expect(events.length).toBeGreaterThanOrEqual(4)
    expect(events[0].phase).toBe('prepare')
    expect(events[events.length - 1].phase).toBe('finalize')
    expect(events[events.length - 1].ratio).toBe(1)
    for (let i = 1; i < events.length; i++) {
      expect(events[i].ratio).toBeGreaterThanOrEqual(events[i - 1].ratio)
    }
  })

  test('rejects with AbortError when signal is already aborted or aborts mid-loop', async () => {
    const controller = new AbortController()
    controller.abort('cancelled by test')
    const rgba = solidRgba(16, 16, 255, 255, 255, 255)

    let caught: unknown
    try {
      await encodePgs([{ startMs: 1000, endMs: 2000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba }] }], {
        screenWidth: 640,
        screenHeight: 360,
        signal: controller.signal
      })
    } catch (err) {
      caught = err
    }
    expect(caught).toBeInstanceOf(Error)
    expect((caught as Error).name).toBe('AbortError')

    const midController = new AbortController()
    let midCaught: unknown
    try {
      await encodePgs(
        [
          { startMs: 1000, endMs: 2000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba }] },
          { startMs: 3000, endMs: 4000, regions: [{ x: 10, y: 10, width: 16, height: 16, rgba }] }
        ],
        {
          screenWidth: 640,
          screenHeight: 360,
          signal: midController.signal,
          onProgress: (e) => {
            if (e.phase === 'encode' && e.completed === 1) {
              midController.abort()
            }
          }
        }
      )
    } catch (err) {
      midCaught = err
    }
    expect(midCaught).toBeInstanceOf(Error)
    expect((midCaught as Error).name).toBe('AbortError')
  })

  test('SubtitleEncoderWorker handles progress, completion, and AbortSignal termination in mocked browser env', async () => {
    const origWindow = (globalThis as { window?: unknown }).window
    const origWorker = (globalThis as { Worker?: unknown }).Worker
    const origCreateObjectURL = URL.createObjectURL
    const origRevokeObjectURL = URL.revokeObjectURL

    let terminatedCount = 0
    let holdNextJob = false
    const initMessages: Array<{ wasmModule?: unknown }> = []
    const mainCompiledModule = getCompiledEncodeWasmModule()!

    class FakeWorker {
      onmessage: ((event: MessageEvent) => void) | null = null
      onerror: ((event: Event) => void) | null = null

      postMessage(msg: { _id: number; type: string; wasmModule?: unknown }) {
        if (msg.type === 'init') {
          initMessages.push({ wasmModule: msg.wasmModule })
          queueMicrotask(() => {
            this.onmessage?.({
              data: {
                _id: msg._id,
                type: 'initComplete',
                ...(msg.wasmModule ? {} : { wasmModule: mainCompiledModule })
              }
            } as MessageEvent)
          })
          return
        }
        if (holdNextJob) {
          return
        }
        queueMicrotask(() => {
          this.onmessage?.({
            data: {
              _id: msg._id,
              type: 'progress',
              event: { phase: 'encode', completed: 1, total: 1, ratio: 1 }
            }
          } as MessageEvent)
          this.onmessage?.({
            data: { _id: msg._id, type: 'bytes', data: new Uint8Array([0x50, 0x47, 0x00]) }
          } as MessageEvent)
        })
      }

      terminate() {
        terminatedCount++
      }
    }

    ;(globalThis as { window?: unknown }).window = { location: { origin: 'https://example.test' } }
    ;(globalThis as { Worker?: unknown }).Worker = FakeWorker
    URL.createObjectURL = () => 'blob:fake-worker'
    URL.revokeObjectURL = () => {}

    try {
      expect(SubtitleEncoderWorker.isAvailable()).toBe(true)
      const worker = new SubtitleEncoderWorker({
        wasmUrl: 'https://example.test/libbitsub_encode_bg.wasm',
        glueUrl: 'https://example.test/libbitsub_encode.js'
      })

      const encodePgsRequest = {
        type: 'encodePgs' as const,
        cues: [],
        options: {
          screenWidth: 640,
          screenHeight: 360,
          fpsCode: 0,
          matrixCode: 0,
          ditherCode: 0,
          timelineCode: 0,
          strictBluray: true,
          paletteFadeFps: -1
        }
      }

      const progress: EncodeProgressEvent[] = []
      const bytes = await worker.run<Uint8Array>(encodePgsRequest, { onProgress: (e) => progress.push(e) })
      expect(Array.from(bytes)).toEqual([0x50, 0x47, 0x00])
      expect(progress.length).toBe(1)
      expect(worker.isReady).toBe(true)

      holdNextJob = true
      const abortController = new AbortController()
      const hungPromise = worker.run<Uint8Array>(encodePgsRequest, { signal: abortController.signal })
      abortController.abort()
      let abortErr: unknown
      try {
        await hungPromise
      } catch (err) {
        abortErr = err
      }
      expect(abortErr).toBeInstanceOf(Error)
      expect((abortErr as Error).name).toBe('AbortError')
      expect(terminatedCount).toBe(1)
      expect(worker.isReady).toBe(false)

      holdNextJob = false
      const respawnedBytes = await worker.run<Uint8Array>(encodePgsRequest)
      expect(Array.from(respawnedBytes)).toEqual([0x50, 0x47, 0x00])
      expect(initMessages.length).toBe(2)
      expect(initMessages[1].wasmModule).toBeInstanceOf(WebAssembly.Module)

      const defaultWorker = new SubtitleEncoderWorker()
      await defaultWorker.ready()
      expect(initMessages[2].wasmModule).toBe(mainCompiledModule)
      defaultWorker.dispose()

      worker.dispose()
    } finally {
      if (origWindow === undefined) {
        delete (globalThis as { window?: unknown }).window
      } else {
        ;(globalThis as { window?: unknown }).window = origWindow
      }
      if (origWorker === undefined) {
        delete (globalThis as { Worker?: unknown }).Worker
      } else {
        ;(globalThis as { Worker?: unknown }).Worker = origWorker
      }
      URL.createObjectURL = origCreateObjectURL
      URL.revokeObjectURL = origRevokeObjectURL
    }
  })
})
