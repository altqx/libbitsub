/**
 * Shared normalization and wire-code mapping helpers between TypeScript and `pkg-encode` WASM.
 * Kept self-contained so both main-thread encoders and Web Worker payloads share identical rules.
 */

import type {
  BitmapSource,
  ColorMatrix,
  DitherMode,
  DvbBitDepth,
  DvbEncodeOptions,
  DvbFraming,
  EncodeCueInput,
  EncodeIndexedRegionInput,
  EncodeProgressEvent,
  EncodeRegionInput,
  MksEncodeOptions,
  PgsEncodeOptions,
  PgsFrameRate,
  PlainTextCueInput,
  TextBorderStyle,
  TextColorInput,
  TextFormat,
  TextRenderOptions,
  TextStyleOptions,
  TimelineMode,
  VobSubEncodeOptions
} from './types'

export const DEFAULT_MAX_SPU_BYTES = 65_526

export interface NormalizedRgbaRegion {
  kind: 'rgba'
  x: number
  y: number
  width: number
  height: number
  rgba: Uint8Array
}

export interface NormalizedIndexedRegion {
  kind: 'indexed'
  x: number
  y: number
  width: number
  height: number
  indices: Uint8Array
  paletteRgba: Uint8Array
}

export type NormalizedRegion = NormalizedRgbaRegion | NormalizedIndexedRegion

export interface NormalizedCue {
  startMs: number
  endMs: number
  forced: boolean
  fadeInMs: number
  fadeOutMs: number
  regions: NormalizedRegion[]
}

export interface NormalizedTextStyle {
  fontName: string
  fontSize: number
  bold: number
  italic: boolean
  underline: boolean
  strikeout: boolean
  primaryRgba: number
  secondaryRgba: number
  outlineRgba: number
  backRgba: number
  alignment: number
  marginL: number
  marginR: number
  marginV: number
  borderStyleCode: number
  outlineX: number
  outlineY: number
  shadowX: number
  shadowY: number
  scaleX: number
  scaleY: number
  spacing: number
  angleZ: number
}

export interface NormalizedTextRenderConfig {
  animationFps: number
  optimizeSimpleFade: boolean
  fallbackFontFamilies: string[]
  defaultStyle: NormalizedTextStyle | null
}

export interface NormalizedPlainCue {
  startMs: number
  endMs: number
  text: string
  forced: boolean
  style: NormalizedTextStyle | null
}

/** Create a standard DOMException/Error with `name === 'AbortError'`. */
export function createAbortError(reason?: unknown): Error {
  if (reason instanceof Error && reason.name === 'AbortError') {
    return reason
  }
  const message = typeof reason === 'string' && reason.length > 0 ? reason : 'The operation was aborted.'
  if (typeof DOMException !== 'undefined') {
    return new DOMException(message, 'AbortError')
  }
  const err = new Error(message)
  err.name = 'AbortError'
  return err
}

/** Throw an `AbortError` immediately if `signal` is already aborted. */
export function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) {
    throw createAbortError(signal.reason)
  }
}

export function emitProgress(
  onProgress: ((event: EncodeProgressEvent) => void) | undefined,
  phase: EncodeProgressEvent['phase'],
  completed: number,
  total: number
): void {
  if (!onProgress) return
  const safeTotal = Math.max(total, 1)
  const safeCompleted = Math.min(Math.max(completed, 0), safeTotal)
  onProgress({
    phase,
    completed: safeCompleted,
    total: safeTotal,
    ratio: safeCompleted / safeTotal
  })
}

export function toUint8Array(data: Uint8Array | ArrayBuffer): Uint8Array {
  return data instanceof Uint8Array ? data : new Uint8Array(data)
}

export function fpsToCode(fps: PgsFrameRate = 23.976): number {
  switch (fps) {
    case 23.976:
      return 0
    case 24:
      return 1
    case 25:
      return 2
    case 29.97:
      return 3
    case 50:
      return 4
    case 59.94:
      return 5
    case 60:
      return 6
    default:
      throw new Error(`Unsupported PGS frame rate: ${String(fps)}`)
  }
}

export function colorMatrixToCode(matrix: ColorMatrix = 'auto'): number {
  switch (matrix) {
    case 'auto':
      return 0
    case 'bt709-limited':
      return 1
    case 'bt601-limited':
      return 2
    case 'bt601-full':
      return 3
    default:
      throw new Error(`Unsupported color matrix: ${String(matrix)}`)
  }
}

export function ditherModeToCode(mode: DitherMode = 'none'): number {
  switch (mode) {
    case 'none':
      return 0
    case 'floyd-steinberg':
      return 1
    default:
      throw new Error(`Unsupported dither mode: ${String(mode)}`)
  }
}

export function timelineModeToCode(mode: TimelineMode = 'flatten-overlaps'): number {
  switch (mode) {
    case 'flatten-overlaps':
      return 0
    case 'reject-overlaps':
      return 1
    default:
      throw new Error(`Unsupported timeline mode: ${String(mode)}`)
  }
}

export function dvbFramingToCode(framing: DvbFraming = 'pes'): number {
  switch (framing) {
    case 'pes':
      return 0
    case 'dv':
      return 1
    case 'raw':
      return 2
    default:
      throw new Error(`Unsupported DVB framing: ${String(framing)}`)
  }
}

export function textFormatToCode(format: TextFormat = 'auto'): number {
  switch (format) {
    case 'auto':
      return 0
    case 'srt':
      return 1
    case 'vtt':
      return 2
    case 'ass':
      return 3
    case 'plain':
      return 4
    default:
      throw new Error(`Unsupported text format: ${String(format)}`)
  }
}

export function borderStyleToCode(style: TextBorderStyle = 'outline-and-shadow'): number {
  switch (style) {
    case 'outline-and-shadow':
      return 1
    case 'opaque-box':
      return 3
    case 'opaque-box-no-shadow':
      return 4
    default:
      throw new Error(`Unsupported border style: ${String(style)}`)
  }
}

export function packRgbaU32(r: number, g: number, b: number, a: number): number {
  return (((r & 0xff) << 24) | ((g & 0xff) << 16) | ((b & 0xff) << 8) | (a & 0xff)) >>> 0
}

/** Parse `[r, g, b, a]` or `'#RRGGBB'` / `'#RRGGBBAA'` / `'#RGB'` into a packed `0xRRGGBBAA` u32. */
export function parseColorToRgbaU32(color: TextColorInput): number {
  if (typeof color !== 'string') {
    return packRgbaU32(color[0] ?? 0, color[1] ?? 0, color[2] ?? 0, color[3] ?? 255)
  }
  const trimmed = color.trim()
  const hex = trimmed.startsWith('#') ? trimmed.slice(1) : trimmed
  if (hex.length === 3 || hex.length === 4) {
    const r = parseInt(hex[0] + hex[0], 16)
    const g = parseInt(hex[1] + hex[1], 16)
    const b = parseInt(hex[2] + hex[2], 16)
    const a = hex.length === 4 ? parseInt(hex[3] + hex[3], 16) : 255
    if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b) && !Number.isNaN(a)) {
      return packRgbaU32(r, g, b, a)
    }
  } else if (hex.length === 6 || hex.length === 8) {
    const r = parseInt(hex.slice(0, 2), 16)
    const g = parseInt(hex.slice(2, 4), 16)
    const b = parseInt(hex.slice(4, 6), 16)
    const a = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) : 255
    if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b) && !Number.isNaN(a)) {
      return packRgbaU32(r, g, b, a)
    }
  }
  throw new Error(`Invalid color string: "${color}" (expected #RGB, #RGBA, #RRGGBB, or #RRGGBBAA)`)
}

export function normalizePaletteRgb(
  palette: Uint8Array | ReadonlyArray<readonly [number, number, number]> | undefined
): Uint8Array | undefined {
  if (!palette) return undefined
  if (palette instanceof Uint8Array) {
    if (palette.length !== 48) {
      throw new Error(`VobSub palette Uint8Array must be 48 bytes (16 * 3 RGB), got ${palette.length}`)
    }
    return palette
  }
  if (palette.length !== 16) {
    throw new Error(`VobSub palette array must have 16 RGB entries, got ${palette.length}`)
  }
  const flat = new Uint8Array(48)
  for (let i = 0; i < 16; i++) {
    const entry = palette[i]
    flat[i * 3] = entry[0] & 0xff
    flat[i * 3 + 1] = entry[1] & 0xff
    flat[i * 3 + 2] = entry[2] & 0xff
  }
  return flat
}

export function normalizePaletteRgba(
  palette: Uint8Array | ReadonlyArray<readonly [number, number, number, number]>
): Uint8Array {
  if (palette instanceof Uint8Array) {
    return palette
  }
  const flat = new Uint8Array(palette.length * 4)
  for (let i = 0; i < palette.length; i++) {
    const entry = palette[i]
    flat[i * 4] = entry[0] & 0xff
    flat[i * 4 + 1] = entry[1] & 0xff
    flat[i * 4 + 2] = entry[2] & 0xff
    flat[i * 4 + 3] = entry[3] & 0xff
  }
  return flat
}

function isCanvasLike(source: BitmapSource): source is HTMLCanvasElement | OffscreenCanvas {
  return (
    typeof source === 'object' &&
    source !== null &&
    'getContext' in source &&
    typeof (source as HTMLCanvasElement).getContext === 'function'
  )
}

function isImageDataLike(source: BitmapSource): source is ImageData {
  return (
    typeof source === 'object' &&
    source !== null &&
    'data' in source &&
    'width' in source &&
    'height' in source &&
    !(source instanceof Uint8Array) &&
    !(source instanceof Uint8ClampedArray)
  )
}

/** Extract unpremultiplied RGBA bytes and dimensions from a `BitmapSource`. */
export function normalizeBitmapSource(
  source: BitmapSource,
  explicitWidth?: number,
  explicitHeight?: number
): { width: number; height: number; rgba: Uint8Array } {
  if (source instanceof Uint8Array) {
    if (explicitWidth === undefined || explicitHeight === undefined) {
      throw new Error('width and height are required when passing raw Uint8Array RGBA data')
    }
    return { width: explicitWidth, height: explicitHeight, rgba: source }
  }
  if (source instanceof Uint8ClampedArray) {
    if (explicitWidth === undefined || explicitHeight === undefined) {
      throw new Error('width and height are required when passing raw Uint8ClampedArray RGBA data')
    }
    return {
      width: explicitWidth,
      height: explicitHeight,
      rgba: new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
    }
  }
  if (isImageDataLike(source)) {
    const data = source.data
    return {
      width: explicitWidth ?? source.width,
      height: explicitHeight ?? source.height,
      rgba: new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
    }
  }
  if (isCanvasLike(source)) {
    const width = source.width
    const height = source.height
    if (width <= 0 || height <= 0) {
      throw new Error(`Canvas source must have positive dimensions, got ${width}x${height}`)
    }
    const ctx = source.getContext('2d') as CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D | null
    if (!ctx) {
      throw new Error('Failed to acquire 2D context from canvas bitmap source')
    }
    const imageData = ctx.getImageData(0, 0, width, height)
    const data = imageData.data
    return {
      width: explicitWidth ?? width,
      height: explicitHeight ?? height,
      rgba: new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
    }
  }
  throw new Error('Unsupported BitmapSource')
}

function isIndexedRegion(region: EncodeRegionInput): region is EncodeIndexedRegionInput {
  return 'indices' in region
}

/** Normalize an `EncodeRegionInput` (RGBA, ImageData, Canvas, or Indexed) into wire-ready buffers. */
export function normalizeRegionInput(region: EncodeRegionInput): NormalizedRegion {
  if (isIndexedRegion(region)) {
    return {
      kind: 'indexed',
      x: Math.max(0, Math.round(region.x)),
      y: Math.max(0, Math.round(region.y)),
      width: Math.round(region.width),
      height: Math.round(region.height),
      indices: region.indices,
      paletteRgba: normalizePaletteRgba(region.palette)
    }
  }
  const { width, height, rgba } = normalizeBitmapSource(region.rgba, region.width, region.height)
  return {
    kind: 'rgba',
    x: Math.max(0, Math.round(region.x)),
    y: Math.max(0, Math.round(region.y)),
    width: Math.round(width),
    height: Math.round(height),
    rgba
  }
}

/** Normalize an `EncodeCueInput` (regions, `SubtitleData`, or bitmap surface) into wire-ready regions. */
export function normalizeCueInput(cue: EncodeCueInput): NormalizedCue {
  const startMs = Math.max(0, Math.round(cue.startMs))
  const endMs = Math.max(0, Math.round(cue.endMs))
  const forced = Boolean(cue.forced)
  const fadeInMs = Math.max(0, Math.round(cue.fade?.fadeInMs ?? 0))
  const fadeOutMs = Math.max(0, Math.round(cue.fade?.fadeOutMs ?? 0))

  if ('subtitleData' in cue) {
    const regions: NormalizedRegion[] = cue.subtitleData.compositionData.map((comp) => {
      const data = comp.pixelData.data
      return {
        kind: 'rgba',
        x: Math.max(0, Math.round(comp.x)),
        y: Math.max(0, Math.round(comp.y)),
        width: comp.pixelData.width,
        height: comp.pixelData.height,
        rgba: new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
      }
    })
    return { startMs, endMs, forced, fadeInMs, fadeOutMs, regions }
  }

  if ('source' in cue) {
    const { width, height, rgba } = normalizeBitmapSource(cue.source)
    return {
      startMs,
      endMs,
      forced,
      fadeInMs,
      fadeOutMs,
      regions: [
        {
          kind: 'rgba',
          x: Math.max(0, Math.round(cue.x ?? 0)),
          y: Math.max(0, Math.round(cue.y ?? 0)),
          width,
          height,
          rgba
        }
      ]
    }
  }

  return {
    startMs,
    endMs,
    forced,
    fadeInMs,
    fadeOutMs,
    regions: cue.regions.map(normalizeRegionInput)
  }
}

export function resolvePgsOptions(options?: PgsEncodeOptions) {
  return {
    screenWidth: options?.screenWidth ?? 1920,
    screenHeight: options?.screenHeight ?? 1080,
    fpsCode: fpsToCode(options?.frameRate ?? 23.976),
    matrixCode: colorMatrixToCode(options?.colorMatrix ?? 'auto'),
    ditherCode: ditherModeToCode(options?.dither ?? 'none'),
    timelineCode: timelineModeToCode(options?.timelineMode ?? 'flatten-overlaps'),
    strictBluray: options?.strictBluray ?? true,
    paletteFadeFps: options?.paletteFadeFps ?? -1
  }
}

export function resolveVobSubOptions(options?: VobSubEncodeOptions) {
  return {
    screenWidth: options?.screenWidth ?? 720,
    screenHeight: options?.screenHeight ?? 480,
    language: options?.language ?? 'en',
    trackIndex: options?.trackIndex ?? 0,
    paletteRgb: normalizePaletteRgb(options?.palette),
    ditherCode: ditherModeToCode(options?.dither ?? 'none'),
    timelineCode: timelineModeToCode(options?.timelineMode ?? 'flatten-overlaps'),
    allowChgColcon: options?.allowChgColcon ?? true,
    evenHeight: options?.evenHeight ?? true,
    maxSpuBytes: options?.maxSpuBytes ?? DEFAULT_MAX_SPU_BYTES
  }
}

export function resolveMksOptions(options?: MksEncodeOptions) {
  return {
    muxingApp: options?.muxingApp ?? '',
    writingApp: options?.writingApp ?? '',
    zlibDefault: (options?.defaultCompression ?? 'zlib') === 'zlib'
  }
}

export function resolveDvbOptions(options?: DvbEncodeOptions) {
  const bitDepth: DvbBitDepth = options?.bitDepth ?? 8
  return {
    screenWidth: options?.screenWidth ?? 1920,
    screenHeight: options?.screenHeight ?? 1080,
    bitDepth,
    framingCode: dvbFramingToCode(options?.framing ?? 'pes'),
    pageId: options?.pageId ?? 1,
    emitDdsMode: options?.emitDds === undefined ? -1 : options.emitDds ? 1 : 0,
    matrixCode: colorMatrixToCode(options?.colorMatrix ?? 'auto'),
    ditherCode: ditherModeToCode(options?.dither ?? 'none'),
    timelineCode: timelineModeToCode(options?.timelineMode ?? 'flatten-overlaps'),
    evenHeight: options?.evenHeight ?? true
  }
}

export function normalizeTextStyle(style: TextStyleOptions): NormalizedTextStyle {
  const bold = typeof style.bold === 'boolean' ? (style.bold ? 700 : 400) : (style.bold ?? 400)
  return {
    fontName: style.fontName ?? 'Arial',
    fontSize: style.fontSize ?? 48,
    bold,
    italic: Boolean(style.italic),
    underline: Boolean(style.underline),
    strikeout: Boolean(style.strikeout),
    primaryRgba: style.primaryColor ? parseColorToRgbaU32(style.primaryColor) : packRgbaU32(255, 255, 255, 255),
    secondaryRgba: style.secondaryColor ? parseColorToRgbaU32(style.secondaryColor) : packRgbaU32(255, 255, 0, 255),
    outlineRgba: style.outlineColor ? parseColorToRgbaU32(style.outlineColor) : packRgbaU32(0, 0, 0, 255),
    backRgba: style.backColor ? parseColorToRgbaU32(style.backColor) : packRgbaU32(0, 0, 0, 128),
    alignment: style.alignment ?? 2,
    marginL: style.marginL ?? 40,
    marginR: style.marginR ?? 40,
    marginV: style.marginV ?? 36,
    borderStyleCode: borderStyleToCode(style.borderStyle ?? 'outline-and-shadow'),
    outlineX: style.outlineX ?? 2.5,
    outlineY: style.outlineY ?? 2.5,
    shadowX: style.shadowX ?? 1.5,
    shadowY: style.shadowY ?? 1.5,
    scaleX: style.scaleX ?? 100,
    scaleY: style.scaleY ?? 100,
    spacing: style.spacing ?? 0,
    angleZ: style.angleZ ?? 0
  }
}

export function normalizeTextRenderConfig(options?: TextRenderOptions): NormalizedTextRenderConfig {
  return {
    animationFps: options?.animationFps !== undefined ? options.animationFps : -1,
    optimizeSimpleFade: options?.optimizeSimpleFade ?? true,
    fallbackFontFamilies: options?.fallbackFontFamilies ? [...options.fallbackFontFamilies] : [],
    defaultStyle: options?.defaultStyle ? normalizeTextStyle(options.defaultStyle) : null
  }
}

export function normalizePlainCueInput(cue: PlainTextCueInput): NormalizedPlainCue {
  return {
    startMs: Math.max(0, Math.round(cue.startMs)),
    endMs: Math.max(0, Math.round(cue.endMs)),
    text: cue.text,
    forced: Boolean(cue.forced),
    style: cue.style ? normalizeTextStyle(cue.style) : null
  }
}
