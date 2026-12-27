import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { readFileSync } from 'node:fs'

import * as modernGlue from '../../pkg/libbitsub'
import * as compatGlue from '../../pkg-compat/libbitsub'
import * as wasmApi from './wasm'

type Glue = typeof modernGlue

const pkgRoot = new URL('../../', import.meta.url)
const readBytes = (path: string) => readFileSync(new URL(path, pkgRoot))

describe('WASM variant selection', () => {
  beforeEach(() => {
    wasmApi.resetWasmForTests()
  })

  afterEach(() => {
    wasmApi.resetWasmForTests()
  })

  test('uses the modern build when reference types, multi-value, and SIMD128 validate', () => {
    expect(wasmApi.getWasmVariant()).toBe('modern')
    expect(wasmApi.getWasmUrl()).toEndWith('/pkg/libbitsub_bg.wasm')
    expect(wasmApi.getWasmGlueUrl()).toEndWith('/pkg/libbitsub.js')
    expect(wasmApi.getWasmClassicGlueUrl()).toEndWith('/pkg/libbitsub.classic.js')
  })

  test('falls back to the compat build when SIMD128 validation fails despite reference types and multi-value', () => {
    let callCount = 0
    const validate = spyOn(WebAssembly, 'validate').mockImplementation(() => {
      callCount += 1
      return callCount <= 2
    })
    try {
      expect(wasmApi.getWasmVariant()).toBe('compat')
      expect(callCount).toBe(3)
    } finally {
      validate.mockRestore()
    }
    expect(wasmApi.getWasmUrl()).toEndWith('/pkg-compat/libbitsub_bg.wasm')
    expect(wasmApi.getWasmGlueUrl()).toEndWith('/pkg-compat/libbitsub.js')
  })

  test('falls back to the compat build cleanly if WebAssembly.validate throws on SIMD128 probe', async () => {
    let callCount = 0
    const validate = spyOn(WebAssembly, 'validate').mockImplementation(() => {
      callCount += 1
      if (callCount <= 2) return true
      throw new TypeError('unsupported SIMD opcode')
    })
    try {
      expect(wasmApi.getWasmVariant()).toBe('compat')
      expect(callCount).toBe(3)
    } finally {
      validate.mockRestore()
    }
    expect(wasmApi.getWasmUrl()).toEndWith('/pkg-compat/libbitsub_bg.wasm')
    expect(wasmApi.getWasmGlueUrl()).toEndWith('/pkg-compat/libbitsub.js')
    expect(wasmApi.getWasmClassicGlueUrl()).toEndWith('/pkg-compat/libbitsub.classic.js')

    await wasmApi.initWasm()
    const parser = new (wasmApi.getWasm().PgsParser)()
    expect(parser.count).toBe(0)
    parser.free()
  })

  test('falls back to the compat build when the engine rejects those features', async () => {
    const validate = spyOn(WebAssembly, 'validate').mockReturnValue(false)
    try {
      expect(wasmApi.getWasmVariant()).toBe('compat')
    } finally {
      validate.mockRestore()
    }
    expect(wasmApi.getWasmUrl()).toEndWith('/pkg-compat/libbitsub_bg.wasm')
    expect(wasmApi.getWasmGlueUrl()).toEndWith('/pkg-compat/libbitsub.js')
    expect(wasmApi.getWasmClassicGlueUrl()).toEndWith('/pkg-compat/libbitsub.classic.js')

    await wasmApi.initWasm()
    const parser = new (wasmApi.getWasm().VobSubParser)()
    parser.loadFromData(readBytes('src/testfiles/vobsub.idx').toString('utf8'), readBytes('src/testfiles/vobsub.sub'))
    expect(parser.count).toBeGreaterThan(0)
    parser.free()
  })
})

describe('compat build parity', () => {
  function snapshot(glue: Glue, wasmPath: string) {
    const exports = glue.initSync({ module: readBytes(wasmPath) })
    expect(exports.memory).toBeInstanceOf(WebAssembly.Memory)

    const parser = new glue.VobSubParser()
    parser.loadFromData(readBytes('src/testfiles/vobsub.idx').toString('utf8'), readBytes('src/testfiles/vobsub.sub'))

    const frames = []
    for (const index of [0, Math.floor(parser.count / 2), parser.count - 1]) {
      const frame = parser.renderAtIndex(index)
      if (frame) {
        const ptr = frame.getRgbaPtr()
        const len = frame.getRgbaLen()
        const expected = frame.width * frame.height * 4
        expect(len).toBe(expected)
        const zeroCopy = Array.from(new Uint8Array(exports.memory.buffer, ptr, len))
        const copied = Array.from(frame.getRgba())
        expect(zeroCopy).toEqual(copied)
        frames.push({ x: frame.x, y: frame.y, width: frame.width, height: frame.height, rgba: copied })
        frame.free()
      } else {
        frames.push(null)
      }
    }

    const result = {
      count: parser.count,
      language: parser.language,
      trackId: parser.trackId,
      timestamps: Array.from(parser.getTimestamps()),
      frames
    }
    parser.free()
    return result
  }

  test('compat and modern builds decode identically', () => {
    const modern = snapshot(modernGlue, 'pkg/libbitsub_bg.wasm')
    const compat = snapshot(compatGlue as unknown as Glue, 'pkg-compat/libbitsub_bg.wasm')

    expect(modern.count).toBeGreaterThan(0)
    expect(modern.frames.some((frame) => frame !== null && frame.rgba.length > 0)).toBe(true)
    expect(compat).toEqual(modern)
  })

  test('compat and modern builds decode PGS identically via zero-clone SubtitleFrame accessors', () => {
    const pgsBytes = new Uint8Array([
      0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x16, 0x00, 0x13, 0x07, 0x80, 0x04, 0x38, 0x10, 0x00,
      0x00, 0x80, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x20, 0x50, 0x47, 0x00, 0x01, 0x5f, 0x90,
      0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x10, 0x80, 0x80, 0x00, 0x01, 0xeb, 0x80, 0x80, 0xff,
      0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00, 0x13, 0x00, 0x01, 0x00, 0xc0, 0x00, 0x00,
      0x0c, 0x00, 0x04, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x50, 0x47, 0x00, 0x01, 0x5f, 0x90,
      0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00
    ])

    function snapshotPgs(glue: Glue, wasmPath: string) {
      glue.initSync({ module: readBytes(wasmPath) })
      const parser = new glue.PgsParser()
      const count = parser.parse(pgsBytes)
      const frame = parser.renderAtIndex(0)
      expect(frame).toBeDefined()
      const result = {
        count,
        screenWidth: parser.screenWidth,
        screenHeight: parser.screenHeight,
        timestamps: Array.from(parser.getTimestamps()),
        width: frame!.width,
        height: frame!.height,
        compositionCount: frame!.getCompositionCount(),
        x: frame!.getCompositionX(0),
        y: frame!.getCompositionY(0),
        compWidth: frame!.getCompositionWidth(0),
        compHeight: frame!.getCompositionHeight(0),
        rgba: Array.from(frame!.getCompositionRgba(0))
      }
      frame!.free()
      parser.free()
      return result
    }

    const modern = snapshotPgs(modernGlue, 'pkg/libbitsub_bg.wasm')
    const compat = snapshotPgs(compatGlue as unknown as Glue, 'pkg-compat/libbitsub_bg.wasm')
    expect(modern.count).toBe(1)
    expect(modern.compositionCount).toBe(1)
    expect(modern.rgba.length).toBe(4 * 2 * 4)
    expect(compat).toEqual(modern)
  })

  test('classic no-modules glue matches ESM glue for both modern and compat builds', () => {
    const expected = snapshot(modernGlue, 'pkg/libbitsub_bg.wasm')

    for (const [gluePath, wasmPath] of [
      ['pkg/libbitsub.classic.js', 'pkg/libbitsub_bg.wasm'],
      ['pkg-compat/libbitsub.classic.js', 'pkg-compat/libbitsub_bg.wasm']
    ] as const) {
      const glueSource = readBytes(gluePath).toString('utf8')
      const bindgen = new Function(`${glueSource}\nreturn wasm_bindgen;`)() as Glue &
        ((input: { module_or_path: unknown }) => Promise<unknown>)
      expect(typeof bindgen).toBe('function')
      expect(typeof bindgen.initSync).toBe('function')
      const actual = snapshot(bindgen, wasmPath)
      expect(actual).toEqual(expected)
    }
  })
})
