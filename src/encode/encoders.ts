/**
 * High-level stateful encoders, one-shot async encoders, text/ASS rasterization engine,
 * and cross-format subtitle transcoders for `libbitsub/encode`.
 */

import type { OpenedSubtitles } from '../ts/types'
import type {
  DvbEncodeOptions,
  DvbRawCuePacket,
  EncodeCueInput,
  EncodeExecutionOptions,
  EncodedVobSub,
  MksEncodeOptions,
  MksTrackInput,
  PgsEncodeOptions,
  PlainTextCueInput,
  RawVobSubTrack,
  RenderedTextCue,
  TextFormat,
  TextRenderOptions,
  TextToDvbOptions,
  TextToMksOptions,
  TextToPgsOptions,
  TextToVobSubOptions,
  TranscodeOptionsByTarget,
  TranscodeResultByTarget,
  TranscodeSource,
  TranscodeTarget,
  VobSubEncodeOptions
} from './types'
import type {
  WasmDvbEncoder,
  WasmDvbRawPackets,
  WasmEncodedVobSub,
  WasmMksEncoder,
  WasmPgsEncoder,
  WasmRawVobSubTrack,
  WasmRenderedCues,
  WasmTextSubtitleEngine,
  WasmVobSubEncoder
} from '../../pkg-encode/libbitsub_encode'
import {
  emitProgress,
  normalizeCueInput,
  normalizePlainCueInput,
  normalizeTextRenderConfig,
  resolveDvbOptions,
  resolveMksOptions,
  resolvePgsOptions,
  resolveVobSubOptions,
  textFormatToCode,
  throwIfAborted,
  toUint8Array,
  type NormalizedCue,
  type NormalizedRegion,
  type NormalizedTextRenderConfig
} from './internal'
import { getEncodeWasm, initEncodeWasm } from './wasm'
import { getSharedEncodeWorker, isEncodeWorkerAvailable, type WorkerMksTrackPayload } from './worker'

// =============================================================================
// Internal WASM extraction & staging helpers
// =============================================================================

interface RegionTarget {
  addRgbaRegion(x: number, y: number, w: number, h: number, rgba: Uint8Array): void
  addIndexedRegion(x: number, y: number, w: number, h: number, indices: Uint8Array, paletteRgba: Uint8Array): void
}

function pushRegionsToWasm(target: RegionTarget, regions: readonly NormalizedRegion[]): void {
  for (const r of regions) {
    if (r.kind === 'indexed') {
      target.addIndexedRegion(r.x, r.y, r.width, r.height, r.indices, r.paletteRgba)
    } else {
      target.addRgbaRegion(r.x, r.y, r.width, r.height, r.rgba)
    }
  }
}

function extractEncodedVobSub(res: WasmEncodedVobSub): EncodedVobSub {
  try {
    return {
      idx: res.idx,
      sub: res.sub,
      palette: res.palette
    }
  } finally {
    res.free()
  }
}

function extractRawVobSubTrack(res: WasmRawVobSubTrack): RawVobSubTrack {
  try {
    const packets = []
    const count = res.packetCount
    for (let i = 0; i < count; i++) {
      packets.push({
        startMs: res.getPacketStartMs(i),
        durationMs: res.getPacketDurationMs(i),
        forced: res.getPacketForced(i),
        spu: res.getPacketSpu(i)
      })
    }
    return {
      codecPrivate: res.codecPrivate,
      palette: res.palette,
      language: res.language,
      packets
    }
  } finally {
    res.free()
  }
}

function extractDvbRawPackets(res: WasmDvbRawPackets): DvbRawCuePacket[] {
  try {
    const packets: DvbRawCuePacket[] = []
    const count = res.count
    for (let i = 0; i < count; i++) {
      packets.push({
        ptsMs: res.getPtsMs(i),
        payload: res.getPayload(i),
        segmentsOnly: res.getSegmentsOnly(i)
      })
    }
    return packets
  } finally {
    res.free()
  }
}

function extractRenderedCues(res: WasmRenderedCues): RenderedTextCue[] {
  try {
    const cues: RenderedTextCue[] = []
    const cueCount = res.cueCount
    for (let i = 0; i < cueCount; i++) {
      const fadeInMs = res.getCueFadeInMs(i)
      const fadeOutMs = res.getCueFadeOutMs(i)
      const regionCount = res.getCueRegionCount(i)
      const regions = []
      for (let j = 0; j < regionCount; j++) {
        regions.push({
          x: res.getRegionX(i, j),
          y: res.getRegionY(i, j),
          width: res.getRegionWidth(i, j),
          height: res.getRegionHeight(i, j),
          rgba: res.getRegionRgba(i, j)
        })
      }
      cues.push({
        startMs: res.getCueStartMs(i),
        endMs: res.getCueEndMs(i),
        forced: res.getCueForced(i),
        ...(fadeInMs > 0 || fadeOutMs > 0 ? { fade: { fadeInMs, fadeOutMs } } : {}),
        regions
      })
    }
    return cues
  } finally {
    res.free()
  }
}

function applyRenderConfig(engine: WasmTextSubtitleEngine, config: NormalizedTextRenderConfig): void {
  engine.resetRenderOptions()
  engine.setRenderConfig(config.animationFps, config.optimizeSimpleFade)
  engine.clearFallbackFontFamilies()
  for (const family of config.fallbackFontFamilies) {
    engine.addFallbackFontFamily(family)
  }
  if (config.defaultStyle) {
    const s = config.defaultStyle
    engine.setDefaultStyleFont(s.fontName, s.fontSize, s.bold, s.italic, s.underline, s.strikeout)
    engine.setDefaultStyleColors(s.primaryRgba, s.secondaryRgba, s.outlineRgba, s.backRgba)
    engine.setDefaultStyleLayout(
      s.alignment,
      s.marginL,
      s.marginR,
      s.marginV,
      s.borderStyleCode,
      s.outlineX,
      s.outlineY,
      s.shadowX,
      s.shadowY
    )
    engine.setDefaultStyleTransform(s.scaleX, s.scaleY, s.spacing, s.angleZ)
  }
}

function isOpenedSubtitles(source: TranscodeSource): source is OpenedSubtitles {
  return typeof (source as OpenedSubtitles).renderAtIndex === 'function'
}

// =============================================================================
// 1. Stateful & Incremental Encoder Classes
// =============================================================================

/**
 * Stateful and incremental Blu-ray PGS (`.sup`) encoder.
 * Requires `initEncodeWasm()` before construction.
 */
export class PgsEncoder {
  private inner: WasmPgsEncoder | null

  constructor(options?: PgsEncodeOptions) {
    const wasm = getEncodeWasm()
    const o = resolvePgsOptions(options)
    this.inner = new wasm.WasmPgsEncoder(
      o.screenWidth,
      o.screenHeight,
      o.fpsCode,
      o.matrixCode,
      o.ditherCode,
      o.timelineCode,
      o.strictBluray,
      o.paletteFadeFps
    )
  }

  private requireInner(): WasmPgsEncoder {
    if (!this.inner) throw new Error('PgsEncoder has been disposed')
    return this.inner
  }

  /** Queue a cue for timeline flattening and batch emission via `finish()`. */
  addCue(cue: EncodeCueInput): this {
    const enc = this.requireInner()
    const norm = normalizeCueInput(cue)
    enc.beginCue(norm.startMs, norm.endMs, norm.forced, norm.fadeInMs, norm.fadeOutMs)
    pushRegionsToWasm(enc, norm.regions)
    enc.commitCue()
    return this
  }

  /** Incrementally encode a single cue into complete `.sup` bytes right now. */
  encodeCue(cue: EncodeCueInput): Uint8Array {
    const enc = this.requireInner()
    const norm = normalizeCueInput(cue)
    enc.beginCue(norm.startMs, norm.endMs, norm.forced, norm.fadeInMs, norm.fadeOutMs)
    pushRegionsToWasm(enc, norm.regions)
    return enc.encodeCueNow()
  }

  /** Finalize all queued cues and return the complete Blu-ray PGS (`.sup`) stream. */
  finish(): Uint8Array {
    const enc = this.requireInner()
    try {
      return enc.finish()
    } finally {
      this.dispose()
    }
  }

  /** Free underlying WASM memory. */
  dispose(): void {
    if (this.inner) {
      this.inner.free()
      this.inner = null
    }
  }
}

/**
 * Stateful VobSub (`.idx`/`.sub`) and raw `S_VOBSUB` track encoder.
 * Requires `initEncodeWasm()` before construction.
 */
export class VobSubEncoder {
  private inner: WasmVobSubEncoder | null

  constructor(options?: VobSubEncodeOptions) {
    const wasm = getEncodeWasm()
    const o = resolveVobSubOptions(options)
    this.inner = new wasm.WasmVobSubEncoder(
      o.screenWidth,
      o.screenHeight,
      o.language,
      o.trackIndex,
      o.paletteRgb,
      o.ditherCode,
      o.timelineCode,
      o.allowChgColcon,
      o.evenHeight,
      o.maxSpuBytes
    )
  }

  private requireInner(): WasmVobSubEncoder {
    if (!this.inner) throw new Error('VobSubEncoder has been disposed')
    return this.inner
  }

  /** Queue a timed cue for encoding. */
  addCue(cue: EncodeCueInput): this {
    const enc = this.requireInner()
    const norm = normalizeCueInput(cue)
    enc.beginCue(norm.startMs, norm.endMs, norm.forced)
    pushRegionsToWasm(enc, norm.regions)
    enc.commitCue()
    return this
  }

  /** Encode all queued cues into a VobSub `.idx` + `.sub` + palette bundle. */
  finish(): EncodedVobSub {
    const enc = this.requireInner()
    try {
      return extractEncodedVobSub(enc.finish())
    } finally {
      this.dispose()
    }
  }

  /** Encode all queued cues into a container-ready raw `S_VOBSUB` track. */
  finishRawTrack(): RawVobSubTrack {
    const enc = this.requireInner()
    try {
      return extractRawVobSubTrack(enc.finishRawTrack())
    } finally {
      this.dispose()
    }
  }

  /** Free underlying WASM memory. */
  dispose(): void {
    if (this.inner) {
      this.inner.free()
      this.inner = null
    }
  }
}

/**
 * Stateful Matroska `.mks` (`S_VOBSUB`) single- or multi-track container encoder.
 * Requires `initEncodeWasm()` before construction.
 */
export class MksEncoder {
  private inner: WasmMksEncoder | null
  private readonly defaultZlib: boolean

  constructor(options?: MksEncodeOptions) {
    const wasm = getEncodeWasm()
    const o = resolveMksOptions(options)
    this.defaultZlib = o.zlibDefault
    this.inner = new wasm.WasmMksEncoder(o.muxingApp, o.writingApp, o.zlibDefault)
  }

  private requireInner(): WasmMksEncoder {
    if (!this.inner) throw new Error('MksEncoder has been disposed')
    return this.inner
  }

  /** Quantize and add one subtitle track to the `.mks` container. */
  addTrack(track: MksTrackInput): this {
    const enc = this.requireInner()
    const vo = resolveVobSubOptions(track.options)
    const useZlib = track.compression !== undefined ? track.compression === 'zlib' : this.defaultZlib
    enc.beginTrack(
      vo.screenWidth,
      vo.screenHeight,
      vo.language,
      track.trackName,
      track.languageBcp47,
      track.isDefault ?? false,
      track.isForced ?? false,
      useZlib,
      vo.paletteRgb,
      vo.ditherCode,
      vo.timelineCode,
      vo.allowChgColcon,
      vo.evenHeight,
      vo.maxSpuBytes
    )
    for (const cue of track.cues) {
      const norm = normalizeCueInput(cue)
      enc.beginCue(norm.startMs, norm.endMs, norm.forced)
      pushRegionsToWasm(enc, norm.regions)
      enc.commitCue()
    }
    enc.commitTrack()
    return this
  }

  /** Finalize and serialize the Matroska `.mks` binary container. */
  finish(): Uint8Array {
    const enc = this.requireInner()
    try {
      return enc.finish()
    } finally {
      this.dispose()
    }
  }

  /** Free underlying WASM memory. */
  dispose(): void {
    if (this.inner) {
      this.inner.free()
      this.inner = null
    }
  }
}

/**
 * Stateful and incremental ETSI EN 300 743 DVB-SUB encoder.
 * Requires `initEncodeWasm()` before construction.
 */
export class DvbEncoder {
  private inner: WasmDvbEncoder | null

  constructor(options?: DvbEncodeOptions) {
    const wasm = getEncodeWasm()
    const o = resolveDvbOptions(options)
    this.inner = new wasm.WasmDvbEncoder(
      o.screenWidth,
      o.screenHeight,
      o.bitDepth,
      o.framingCode,
      o.pageId,
      o.emitDdsMode,
      o.matrixCode,
      o.ditherCode,
      o.timelineCode,
      o.evenHeight
    )
  }

  private requireInner(): WasmDvbEncoder {
    if (!this.inner) throw new Error('DvbEncoder has been disposed')
    return this.inner
  }

  /** Queue a cue for batch emission via `finish()` or `finishRawPackets()`. */
  addCue(cue: EncodeCueInput): this {
    const enc = this.requireInner()
    const norm = normalizeCueInput(cue)
    enc.beginCue(norm.startMs, norm.endMs, norm.forced)
    pushRegionsToWasm(enc, norm.regions)
    enc.commitCue()
    return this
  }

  /** Incrementally encode a single cue into framed DVB-SUB bytes right now. */
  encodeCue(cue: EncodeCueInput): Uint8Array {
    const enc = this.requireInner()
    const norm = normalizeCueInput(cue)
    enc.beginCue(norm.startMs, norm.endMs, norm.forced)
    pushRegionsToWasm(enc, norm.regions)
    return enc.encodeCueNow()
  }

  /** Finalize all queued cues and return the framed DVB-SUB byte stream. */
  finish(): Uint8Array {
    const enc = this.requireInner()
    try {
      return enc.finish()
    } finally {
      this.dispose()
    }
  }

  /** Finalize all queued cues and return per-Display-Set timed raw PES data-field packets. */
  finishRawPackets(): DvbRawCuePacket[] {
    const enc = this.requireInner()
    try {
      return extractDvbRawPackets(enc.finishRawPackets())
    } finally {
      this.dispose()
    }
  }

  /** Free underlying WASM memory. */
  dispose(): void {
    if (this.inner) {
      this.inner.free()
      this.inner = null
    }
  }
}

/**
 * Pure-Rust WASM text subtitle parser (SRT, WebVTT, full ASS/SSA) and rasterization engine.
 * Reuse an instance across multiple encodes to keep loaded font faces cached in memory.
 * Requires `initEncodeWasm()` before construction.
 */
export class TextSubtitleEngine {
  private inner: WasmTextSubtitleEngine | null

  constructor() {
    const wasm = getEncodeWasm()
    this.inner = new wasm.WasmTextSubtitleEngine()
  }

  private requireInner(): WasmTextSubtitleEngine {
    if (!this.inner) throw new Error('TextSubtitleEngine has been disposed')
    return this.inner
  }

  /** Load raw `.ttf`, `.otf`, or `.ttc` font bytes into the engine. Returns faces loaded. */
  addFontData(fontData: Uint8Array | ArrayBuffer): number {
    return this.requireInner().addFontData(toUint8Array(fontData))
  }

  /** Number of font faces currently loaded in the engine. */
  get fontCount(): number {
    return this.requireInner().fontCount()
  }

  private stagePlainCues(
    cues: readonly PlainTextCueInput[],
    renderOptions?: TextRenderOptions
  ): WasmTextSubtitleEngine {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    engine.clearPlainCues()
    for (const cue of cues) {
      const norm = normalizePlainCueInput(cue)
      if (norm.style) {
        const s = norm.style
        engine.beginPlainCueStyle()
        engine.setPlainCueStyleFont(s.fontName, s.fontSize, s.bold, s.italic, s.underline, s.strikeout)
        engine.setPlainCueStyleColors(s.primaryRgba, s.secondaryRgba, s.outlineRgba, s.backRgba)
        engine.setPlainCueStyleLayout(
          s.alignment,
          s.marginL,
          s.marginR,
          s.marginV,
          s.borderStyleCode,
          s.outlineX,
          s.outlineY,
          s.shadowX,
          s.shadowY
        )
        engine.setPlainCueStyleTransform(s.scaleX, s.scaleY, s.spacing, s.angleZ)
      }
      engine.addPlainCue(norm.startMs, norm.endMs, norm.text, norm.forced)
    }
    return engine
  }

  /** Parse and rasterize SRT, WebVTT, or ASS/SSA text into tightly cropped RGBA cues. */
  renderText(input: string, format: TextFormat = 'auto', renderOptions?: TextRenderOptions): RenderedTextCue[] {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    const width = renderOptions?.screenWidth ?? 1920
    const height = renderOptions?.screenHeight ?? 1080
    return extractRenderedCues(engine.renderTextToCues(input, textFormatToCode(format), width, height))
  }

  /** Rasterize programmatic styled plain text cues into tightly cropped RGBA cues. */
  renderPlainCues(cues: readonly PlainTextCueInput[], renderOptions?: TextRenderOptions): RenderedTextCue[] {
    const engine = this.stagePlainCues(cues, renderOptions)
    const width = renderOptions?.screenWidth ?? 1920
    const height = renderOptions?.screenHeight ?? 1080
    return extractRenderedCues(engine.renderPlainCues(width, height))
  }

  /** Parse, rasterize, and encode SRT/WebVTT/ASS text to Blu-ray PGS (`.sup`). */
  encodeTextToPgs(
    input: string,
    format: TextFormat = 'auto',
    renderOptions?: TextRenderOptions,
    pgsOptions?: PgsEncodeOptions
  ): Uint8Array {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    const p = resolvePgsOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...pgsOptions
    })
    return engine.encodeTextToPgs(
      input,
      textFormatToCode(format),
      p.screenWidth,
      p.screenHeight,
      p.fpsCode,
      p.matrixCode,
      p.ditherCode,
      p.timelineCode,
      p.strictBluray,
      p.paletteFadeFps
    )
  }

  /** Parse, rasterize, and encode SRT/WebVTT/ASS text to VobSub (`.idx` + `.sub`). */
  encodeTextToVobSub(
    input: string,
    format: TextFormat = 'auto',
    renderOptions?: TextRenderOptions,
    vobsubOptions?: VobSubEncodeOptions
  ): EncodedVobSub {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    const v = resolveVobSubOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...vobsubOptions
    })
    return extractEncodedVobSub(
      engine.encodeTextToVobSub(
        input,
        textFormatToCode(format),
        v.screenWidth,
        v.screenHeight,
        v.language,
        v.trackIndex,
        v.paletteRgb,
        v.ditherCode,
        v.timelineCode,
        v.allowChgColcon,
        v.evenHeight,
        v.maxSpuBytes
      )
    )
  }

  /** Parse, rasterize, and encode SRT/WebVTT/ASS text to Matroska `.mks` (`S_VOBSUB`). */
  encodeTextToMks(
    input: string,
    format: TextFormat = 'auto',
    renderOptions?: TextRenderOptions,
    vobsubOptions?: VobSubEncodeOptions,
    mksOptions?: MksEncodeOptions & {
      trackName?: string
      languageBcp47?: string
      isDefault?: boolean
      isForced?: boolean
      compression?: 'zlib' | 'none'
    }
  ): Uint8Array {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    const v = resolveVobSubOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...vobsubOptions
    })
    const m = resolveMksOptions(mksOptions)
    const useZlib = mksOptions?.compression !== undefined ? mksOptions.compression === 'zlib' : m.zlibDefault
    return engine.encodeTextToMks(
      input,
      textFormatToCode(format),
      v.screenWidth,
      v.screenHeight,
      v.language,
      mksOptions?.trackName,
      mksOptions?.languageBcp47,
      mksOptions?.isDefault ?? true,
      mksOptions?.isForced ?? false,
      useZlib,
      v.paletteRgb,
      v.ditherCode,
      v.timelineCode,
      v.allowChgColcon,
      v.evenHeight,
      v.maxSpuBytes,
      m.muxingApp,
      m.writingApp
    )
  }

  /** Parse, rasterize, and encode SRT/WebVTT/ASS text to DVB-SUB (ETSI EN 300 743). */
  encodeTextToDvb(
    input: string,
    format: TextFormat = 'auto',
    renderOptions?: TextRenderOptions,
    dvbOptions?: DvbEncodeOptions
  ): Uint8Array {
    const engine = this.requireInner()
    applyRenderConfig(engine, normalizeTextRenderConfig(renderOptions))
    const d = resolveDvbOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...dvbOptions
    })
    return engine.encodeTextToDvb(
      input,
      textFormatToCode(format),
      d.screenWidth,
      d.screenHeight,
      d.bitDepth,
      d.framingCode,
      d.pageId,
      d.emitDdsMode,
      d.matrixCode,
      d.ditherCode,
      d.timelineCode,
      d.evenHeight
    )
  }

  /** Rasterize and encode programmatic plain text cues to Blu-ray PGS (`.sup`). */
  encodePlainCuesToPgs(
    cues: readonly PlainTextCueInput[],
    renderOptions?: TextRenderOptions,
    pgsOptions?: PgsEncodeOptions
  ): Uint8Array {
    const engine = this.stagePlainCues(cues, renderOptions)
    const p = resolvePgsOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...pgsOptions
    })
    return engine.encodePlainCuesToPgs(
      p.screenWidth,
      p.screenHeight,
      p.fpsCode,
      p.matrixCode,
      p.ditherCode,
      p.timelineCode,
      p.strictBluray,
      p.paletteFadeFps
    )
  }

  /** Rasterize and encode programmatic plain text cues to VobSub (`.idx` + `.sub`). */
  encodePlainCuesToVobSub(
    cues: readonly PlainTextCueInput[],
    renderOptions?: TextRenderOptions,
    vobsubOptions?: VobSubEncodeOptions
  ): EncodedVobSub {
    const engine = this.stagePlainCues(cues, renderOptions)
    const v = resolveVobSubOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...vobsubOptions
    })
    return extractEncodedVobSub(
      engine.encodePlainCuesToVobSub(
        v.screenWidth,
        v.screenHeight,
        v.language,
        v.trackIndex,
        v.paletteRgb,
        v.ditherCode,
        v.timelineCode,
        v.allowChgColcon,
        v.evenHeight,
        v.maxSpuBytes
      )
    )
  }

  /** Rasterize and encode programmatic plain text cues to Matroska `.mks` (`S_VOBSUB`). */
  encodePlainCuesToMks(
    cues: readonly PlainTextCueInput[],
    renderOptions?: TextRenderOptions,
    vobsubOptions?: VobSubEncodeOptions,
    mksOptions?: MksEncodeOptions & {
      trackName?: string
      languageBcp47?: string
      isDefault?: boolean
      isForced?: boolean
      compression?: 'zlib' | 'none'
    }
  ): Uint8Array {
    const engine = this.stagePlainCues(cues, renderOptions)
    const v = resolveVobSubOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...vobsubOptions
    })
    const m = resolveMksOptions(mksOptions)
    const useZlib = mksOptions?.compression !== undefined ? mksOptions.compression === 'zlib' : m.zlibDefault
    return engine.encodePlainCuesToMks(
      v.screenWidth,
      v.screenHeight,
      v.language,
      mksOptions?.trackName,
      mksOptions?.languageBcp47,
      mksOptions?.isDefault ?? true,
      mksOptions?.isForced ?? false,
      useZlib,
      v.paletteRgb,
      v.ditherCode,
      v.timelineCode,
      v.allowChgColcon,
      v.evenHeight,
      v.maxSpuBytes,
      m.muxingApp,
      m.writingApp
    )
  }

  /** Rasterize and encode programmatic plain text cues to DVB-SUB (ETSI EN 300 743). */
  encodePlainCuesToDvb(
    cues: readonly PlainTextCueInput[],
    renderOptions?: TextRenderOptions,
    dvbOptions?: DvbEncodeOptions
  ): Uint8Array {
    const engine = this.stagePlainCues(cues, renderOptions)
    const d = resolveDvbOptions({
      screenWidth: renderOptions?.screenWidth,
      screenHeight: renderOptions?.screenHeight,
      ...dvbOptions
    })
    return engine.encodePlainCuesToDvb(
      d.screenWidth,
      d.screenHeight,
      d.bitDepth,
      d.framingCode,
      d.pageId,
      d.emitDdsMode,
      d.matrixCode,
      d.ditherCode,
      d.timelineCode,
      d.evenHeight
    )
  }

  /** Free underlying WASM memory. */
  dispose(): void {
    if (this.inner) {
      this.inner.free()
      this.inner = null
    }
  }
}

// =============================================================================
// 2. One-Shot Async Graphical Encoders
// =============================================================================

/** Encode timed bitmap cues to Blu-ray PGS (`.sup`). */
export async function encodePgs(
  cues: readonly EncodeCueInput[],
  options?: PgsEncodeOptions & EncodeExecutionOptions
): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const normCues = cues.map(normalizeCueInput)
  const resolved = resolvePgsOptions(options)

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>({ type: 'encodePgs', cues: normCues, options: resolved }, options)
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  return runPgsMainThread(normCues, resolved, options)
}

function runPgsMainThread(
  cues: readonly NormalizedCue[],
  o: ReturnType<typeof resolvePgsOptions>,
  exec?: EncodeExecutionOptions
): Uint8Array {
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmPgsEncoder(
    o.screenWidth,
    o.screenHeight,
    o.fpsCode,
    o.matrixCode,
    o.ditherCode,
    o.timelineCode,
    o.strictBluray,
    o.paletteFadeFps
  )
  try {
    const total = Math.max(cues.length, 1)
    emitProgress(exec?.onProgress, 'prepare', 0, total)
    for (let i = 0; i < cues.length; i++) {
      throwIfAborted(exec?.signal)
      const c = cues[i]
      enc.beginCue(c.startMs, c.endMs, c.forced, c.fadeInMs, c.fadeOutMs)
      pushRegionsToWasm(enc, c.regions)
      enc.commitCue()
      emitProgress(exec?.onProgress, 'encode', i + 1, total)
    }
    throwIfAborted(exec?.signal)
    const result = enc.finish()
    emitProgress(exec?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

/** Encode timed bitmap cues to VobSub (`.idx` + `.sub` + 16-entry RGB palette). */
export async function encodeVobSub(
  cues: readonly EncodeCueInput[],
  options?: VobSubEncodeOptions & EncodeExecutionOptions
): Promise<EncodedVobSub> {
  throwIfAborted(options?.signal)
  const normCues = cues.map(normalizeCueInput)
  const resolved = resolveVobSubOptions(options)

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<EncodedVobSub>(
      { type: 'encodeVobSub', cues: normCues, options: resolved },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  return runVobSubMainThread(normCues, resolved, options)
}

function runVobSubMainThread(
  cues: readonly NormalizedCue[],
  o: ReturnType<typeof resolveVobSubOptions>,
  exec?: EncodeExecutionOptions
): EncodedVobSub {
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmVobSubEncoder(
    o.screenWidth,
    o.screenHeight,
    o.language,
    o.trackIndex,
    o.paletteRgb,
    o.ditherCode,
    o.timelineCode,
    o.allowChgColcon,
    o.evenHeight,
    o.maxSpuBytes
  )
  try {
    const total = Math.max(cues.length, 1)
    emitProgress(exec?.onProgress, 'prepare', 0, total)
    for (let i = 0; i < cues.length; i++) {
      throwIfAborted(exec?.signal)
      const c = cues[i]
      enc.beginCue(c.startMs, c.endMs, c.forced)
      pushRegionsToWasm(enc, c.regions)
      enc.commitCue()
      emitProgress(exec?.onProgress, 'encode', i + 1, total)
    }
    throwIfAborted(exec?.signal)
    const result = extractEncodedVobSub(enc.finish())
    emitProgress(exec?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

/** Encode timed bitmap cues to a container-ready raw `S_VOBSUB` track (`CodecPrivate` + raw SPU packets). */
export async function encodeVobSubRawTrack(
  cues: readonly EncodeCueInput[],
  options?: VobSubEncodeOptions & EncodeExecutionOptions
): Promise<RawVobSubTrack> {
  throwIfAborted(options?.signal)
  const normCues = cues.map(normalizeCueInput)
  const resolved = resolveVobSubOptions(options)

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<RawVobSubTrack>(
      { type: 'encodeVobSubRawTrack', cues: normCues, options: resolved },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmVobSubEncoder(
    resolved.screenWidth,
    resolved.screenHeight,
    resolved.language,
    resolved.trackIndex,
    resolved.paletteRgb,
    resolved.ditherCode,
    resolved.timelineCode,
    resolved.allowChgColcon,
    resolved.evenHeight,
    resolved.maxSpuBytes
  )
  try {
    const total = Math.max(normCues.length, 1)
    emitProgress(options?.onProgress, 'prepare', 0, total)
    for (let i = 0; i < normCues.length; i++) {
      throwIfAborted(options?.signal)
      const c = normCues[i]
      enc.beginCue(c.startMs, c.endMs, c.forced)
      pushRegionsToWasm(enc, c.regions)
      enc.commitCue()
      emitProgress(options?.onProgress, 'encode', i + 1, total)
    }
    throwIfAborted(options?.signal)
    const result = extractRawVobSubTrack(enc.finishRawTrack())
    emitProgress(options?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

/** Encode timed bitmap cues to a single-track Matroska `.mks` (`S_VOBSUB`) container. */
export async function encodeVobSubMks(
  cues: readonly EncodeCueInput[],
  options?: VobSubEncodeOptions &
    MksEncodeOptions &
    EncodeExecutionOptions & {
      trackName?: string
      languageBcp47?: string
      isDefault?: boolean
      isForced?: boolean
      compression?: 'zlib' | 'none'
    }
): Promise<Uint8Array> {
  return encodeVobSubMksMulti(
    [
      {
        cues,
        options,
        trackName: options?.trackName,
        languageBcp47: options?.languageBcp47,
        isDefault: options?.isDefault ?? true,
        isForced: options?.isForced ?? false,
        compression: options?.compression ?? options?.defaultCompression ?? 'zlib'
      }
    ],
    options
  )
}

/** Encode one or more `S_VOBSUB` tracks into an interleaved Matroska `.mks` container. */
export async function encodeVobSubMksMulti(
  tracks: readonly MksTrackInput[],
  options?: MksEncodeOptions & EncodeExecutionOptions
): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const resolvedMks = resolveMksOptions(options)
  const payloads: WorkerMksTrackPayload[] = tracks.map((t) => ({
    cues: t.cues.map(normalizeCueInput),
    vobsub: resolveVobSubOptions(t.options),
    trackName: t.trackName,
    languageBcp47: t.languageBcp47,
    isDefault: t.isDefault ?? false,
    isForced: t.isForced ?? false,
    useZlib: t.compression !== undefined ? t.compression === 'zlib' : resolvedMks.zlibDefault
  }))

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>(
      { type: 'encodeVobSubMksMulti', tracks: payloads, options: resolvedMks },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmMksEncoder(resolvedMks.muxingApp, resolvedMks.writingApp, resolvedMks.zlibDefault)
  try {
    const total = Math.max(
      payloads.reduce((sum, tr) => sum + tr.cues.length, 0),
      1
    )
    let done = 0
    emitProgress(options?.onProgress, 'prepare', 0, total)
    for (const tr of payloads) {
      throwIfAborted(options?.signal)
      const vo = tr.vobsub
      enc.beginTrack(
        vo.screenWidth,
        vo.screenHeight,
        vo.language,
        tr.trackName,
        tr.languageBcp47,
        tr.isDefault,
        tr.isForced,
        tr.useZlib,
        vo.paletteRgb,
        vo.ditherCode,
        vo.timelineCode,
        vo.allowChgColcon,
        vo.evenHeight,
        vo.maxSpuBytes
      )
      for (const c of tr.cues) {
        throwIfAborted(options?.signal)
        enc.beginCue(c.startMs, c.endMs, c.forced)
        pushRegionsToWasm(enc, c.regions)
        enc.commitCue()
        done++
        emitProgress(options?.onProgress, 'encode', done, total)
      }
      enc.commitTrack()
    }
    throwIfAborted(options?.signal)
    const result = enc.finish()
    emitProgress(options?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

/** Encode timed bitmap cues to ETSI EN 300 743 DVB-SUB (PES, DV, or raw framing). */
export async function encodeDvb(
  cues: readonly EncodeCueInput[],
  options?: DvbEncodeOptions & EncodeExecutionOptions
): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const normCues = cues.map(normalizeCueInput)
  const resolved = resolveDvbOptions(options)

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>({ type: 'encodeDvb', cues: normCues, options: resolved }, options)
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  return runDvbMainThread(normCues, resolved, options)
}

function runDvbMainThread(
  cues: readonly NormalizedCue[],
  o: ReturnType<typeof resolveDvbOptions>,
  exec?: EncodeExecutionOptions
): Uint8Array {
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmDvbEncoder(
    o.screenWidth,
    o.screenHeight,
    o.bitDepth,
    o.framingCode,
    o.pageId,
    o.emitDdsMode,
    o.matrixCode,
    o.ditherCode,
    o.timelineCode,
    o.evenHeight
  )
  try {
    const total = Math.max(cues.length, 1)
    emitProgress(exec?.onProgress, 'prepare', 0, total)
    for (let i = 0; i < cues.length; i++) {
      throwIfAborted(exec?.signal)
      const c = cues[i]
      enc.beginCue(c.startMs, c.endMs, c.forced)
      pushRegionsToWasm(enc, c.regions)
      enc.commitCue()
      emitProgress(exec?.onProgress, 'encode', i + 1, total)
    }
    throwIfAborted(exec?.signal)
    const result = enc.finish()
    emitProgress(exec?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

/** Encode timed bitmap cues to per-Display-Set timed raw DVB-SUB PES data-field packets. */
export async function encodeDvbRawPackets(
  cues: readonly EncodeCueInput[],
  options?: DvbEncodeOptions & EncodeExecutionOptions
): Promise<DvbRawCuePacket[]> {
  throwIfAborted(options?.signal)
  const normCues = cues.map(normalizeCueInput)
  const resolved = resolveDvbOptions(options)

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<DvbRawCuePacket[]>(
      { type: 'encodeDvbRawPackets', cues: normCues, options: resolved },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  const wasm = getEncodeWasm()
  const enc = new wasm.WasmDvbEncoder(
    resolved.screenWidth,
    resolved.screenHeight,
    resolved.bitDepth,
    resolved.framingCode,
    resolved.pageId,
    resolved.emitDdsMode,
    resolved.matrixCode,
    resolved.ditherCode,
    resolved.timelineCode,
    resolved.evenHeight
  )
  try {
    const total = Math.max(normCues.length, 1)
    emitProgress(options?.onProgress, 'prepare', 0, total)
    for (let i = 0; i < normCues.length; i++) {
      throwIfAborted(options?.signal)
      const c = normCues[i]
      enc.beginCue(c.startMs, c.endMs, c.forced)
      pushRegionsToWasm(enc, c.regions)
      enc.commitCue()
      emitProgress(options?.onProgress, 'encode', i + 1, total)
    }
    throwIfAborted(options?.signal)
    const result = extractDvbRawPackets(enc.finishRawPackets())
    emitProgress(options?.onProgress, 'finalize', total, total)
    return result
  } finally {
    enc.free()
  }
}

// =============================================================================
// 3. One-Shot Async Text-to-Format Encoders (SRT, WebVTT, ASS/SSA)
// =============================================================================

/** Parse SRT/WebVTT/ASS text, rasterize with loaded fonts, and encode to Blu-ray PGS (`.sup`). */
export async function encodeTextToPgs(input: string, options?: TextToPgsOptions): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const formatCode = textFormatToCode(options?.format ?? 'auto')
  const fonts = (options?.fonts ?? []).map(toUint8Array)
  const render = normalizeTextRenderConfig(options?.render)
  const pgs = resolvePgsOptions({
    screenWidth: options?.render?.screenWidth,
    screenHeight: options?.render?.screenHeight,
    ...options?.pgs
  })

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>(
      { type: 'encodeTextToPgs', input, formatCode, fonts, render, pgs },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  emitProgress(options?.onProgress, 'rasterize', 0, 2)
  const engine = new TextSubtitleEngine()
  try {
    for (const font of fonts) {
      engine.addFontData(font)
    }
    throwIfAborted(options?.signal)
    const result = engine.encodeTextToPgs(input, options?.format ?? 'auto', options?.render, options?.pgs)
    emitProgress(options?.onProgress, 'finalize', 2, 2)
    return result
  } finally {
    engine.dispose()
  }
}

/** Parse SRT/WebVTT/ASS text, rasterize with loaded fonts, and encode to VobSub (`.idx` + `.sub`). */
export async function encodeTextToVobSub(input: string, options?: TextToVobSubOptions): Promise<EncodedVobSub> {
  throwIfAborted(options?.signal)
  const formatCode = textFormatToCode(options?.format ?? 'auto')
  const fonts = (options?.fonts ?? []).map(toUint8Array)
  const render = normalizeTextRenderConfig(options?.render)
  const vobsub = resolveVobSubOptions({
    screenWidth: options?.render?.screenWidth,
    screenHeight: options?.render?.screenHeight,
    ...options?.vobsub
  })

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<EncodedVobSub>(
      { type: 'encodeTextToVobSub', input, formatCode, fonts, render, vobsub },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  emitProgress(options?.onProgress, 'rasterize', 0, 2)
  const engine = new TextSubtitleEngine()
  try {
    for (const font of fonts) {
      engine.addFontData(font)
    }
    throwIfAborted(options?.signal)
    const result = engine.encodeTextToVobSub(input, options?.format ?? 'auto', options?.render, options?.vobsub)
    emitProgress(options?.onProgress, 'finalize', 2, 2)
    return result
  } finally {
    engine.dispose()
  }
}

/** Parse SRT/WebVTT/ASS text, rasterize with loaded fonts, and encode to Matroska `.mks` (`S_VOBSUB`). */
export async function encodeTextToMks(input: string, options?: TextToMksOptions): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const formatCode = textFormatToCode(options?.format ?? 'auto')
  const fonts = (options?.fonts ?? []).map(toUint8Array)
  const render = normalizeTextRenderConfig(options?.render)
  const vobsub = resolveVobSubOptions({
    screenWidth: options?.render?.screenWidth,
    screenHeight: options?.render?.screenHeight,
    ...options?.vobsub
  })
  const mks = resolveMksOptions(options?.mks)
  const useZlib = options?.compression !== undefined ? options.compression === 'zlib' : mks.zlibDefault

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>(
      {
        type: 'encodeTextToMks',
        input,
        formatCode,
        fonts,
        render,
        vobsub,
        mks,
        trackName: options?.trackName,
        languageBcp47: options?.languageBcp47,
        isDefault: options?.isDefault ?? true,
        isForced: options?.isForced ?? false,
        useZlib
      },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  emitProgress(options?.onProgress, 'rasterize', 0, 2)
  const engine = new TextSubtitleEngine()
  try {
    for (const font of fonts) {
      engine.addFontData(font)
    }
    throwIfAborted(options?.signal)
    const result = engine.encodeTextToMks(input, options?.format ?? 'auto', options?.render, options?.vobsub, {
      ...options?.mks,
      trackName: options?.trackName,
      languageBcp47: options?.languageBcp47,
      isDefault: options?.isDefault,
      isForced: options?.isForced,
      compression: options?.compression
    })
    emitProgress(options?.onProgress, 'finalize', 2, 2)
    return result
  } finally {
    engine.dispose()
  }
}

/** Parse SRT/WebVTT/ASS text, rasterize with loaded fonts, and encode to DVB-SUB (ETSI EN 300 743). */
export async function encodeTextToDvb(input: string, options?: TextToDvbOptions): Promise<Uint8Array> {
  throwIfAborted(options?.signal)
  const formatCode = textFormatToCode(options?.format ?? 'auto')
  const fonts = (options?.fonts ?? []).map(toUint8Array)
  const render = normalizeTextRenderConfig(options?.render)
  const dvb = resolveDvbOptions({
    screenWidth: options?.render?.screenWidth,
    screenHeight: options?.render?.screenHeight,
    ...options?.dvb
  })

  if (options?.useWorker && isEncodeWorkerAvailable()) {
    return getSharedEncodeWorker().run<Uint8Array>(
      { type: 'encodeTextToDvb', input, formatCode, fonts, render, dvb },
      options
    )
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  emitProgress(options?.onProgress, 'rasterize', 0, 2)
  const engine = new TextSubtitleEngine()
  try {
    for (const font of fonts) {
      engine.addFontData(font)
    }
    throwIfAborted(options?.signal)
    const result = engine.encodeTextToDvb(input, options?.format ?? 'auto', options?.render, options?.dvb)
    emitProgress(options?.onProgress, 'finalize', 2, 2)
    return result
  } finally {
    engine.dispose()
  }
}

// =============================================================================
// 4. Cross-Format Subtitle Transcoding
// =============================================================================

/**
 * Transcode a graphical subtitle stream (raw PGS/VobSub/MKS/DVB bytes or an `OpenedSubtitles`
 * handle from `libbitsub`) into any target graphical subtitle format.
 */
export async function transcodeSubtitles<T extends TranscodeTarget>(
  source: TranscodeSource,
  target: T,
  options?: TranscodeOptionsByTarget[T]
): Promise<TranscodeResultByTarget[T]> {
  throwIfAborted(options?.signal)

  // Path A: OpenedSubtitles instance -> extract rendered cues on main thread, then encode.
  if (isOpenedSubtitles(source)) {
    const cues: EncodeCueInput[] = []
    const count = source.metadata.cueCount
    const timestamps = source.timestamps
    for (let i = 0; i < count; i++) {
      throwIfAborted(options?.signal)
      let startTime: number
      let endTime: number
      if (typeof source.getCueEndTime === 'function' && i < timestamps.length) {
        startTime = timestamps[i]
        endTime = source.getCueEndTime(i)
      } else {
        const meta = source.getCueMetadata(i, { includeBounds: false })
        if (!meta) continue
        startTime = meta.startTime
        endTime = meta.endTime
      }
      if (!(endTime > startTime)) continue
      const data = source.renderAtIndex(i)
      if (!data || data.compositionData.length === 0) continue
      cues.push({
        startMs: Math.round(startTime),
        endMs: Math.round(endTime),
        subtitleData: data
      })
    }
    const baseDims = {
      screenWidth: source.metadata.screenWidth || undefined,
      screenHeight: source.metadata.screenHeight || undefined
    }
    if (target === 'pgs') {
      return (await encodePgs(cues, {
        ...baseDims,
        ...(options as TranscodeOptionsByTarget['pgs'])
      })) as TranscodeResultByTarget[T]
    }
    if (target === 'vobsub') {
      const o = options as TranscodeOptionsByTarget['vobsub'] | undefined
      return (await encodeVobSub(cues, {
        ...baseDims,
        language: o?.language ?? (source.metadata.language || undefined),
        ...o
      })) as TranscodeResultByTarget[T]
    }
    if (target === 'mks') {
      const o = options as TranscodeOptionsByTarget['mks'] | undefined
      return (await encodeVobSubMks(cues, {
        ...baseDims,
        language: o?.language ?? (source.metadata.language || undefined),
        ...o
      })) as TranscodeResultByTarget[T]
    }
    return (await encodeDvb(cues, {
      ...baseDims,
      ...(options as TranscodeOptionsByTarget['dvb'])
    })) as TranscodeResultByTarget[T]
  }

  // Path B: Binary source -> direct Rust WASM decode + re-encode!
  const overrideWidth = (options as { screenWidth?: number } | undefined)?.screenWidth ?? 0
  const overrideHeight = (options as { screenHeight?: number } | undefined)?.screenHeight ?? 0

  const workerSource =
    source.format === 'vobsub'
      ? { format: 'vobsub' as const, idxContent: source.idxContent, subData: toUint8Array(source.subData) }
      : { format: source.format, data: toUint8Array(source.data) }

  if (options?.useWorker && isEncodeWorkerAvailable() && source.format !== target) {
    if (target === 'pgs') {
      return (await getSharedEncodeWorker().run<Uint8Array>(
        {
          type: 'transcode',
          source: workerSource,
          target: 'pgs',
          pgs: resolvePgsOptions(options as TranscodeOptionsByTarget['pgs']),
          overrideWidth,
          overrideHeight
        },
        options
      )) as TranscodeResultByTarget[T]
    }
    if (target === 'vobsub') {
      const o = options as TranscodeOptionsByTarget['vobsub'] | undefined
      return (await getSharedEncodeWorker().run<EncodedVobSub>(
        {
          type: 'transcode',
          source: workerSource,
          target: 'vobsub',
          vobsub: { ...resolveVobSubOptions(o), language: o?.language ?? '' },
          overrideWidth,
          overrideHeight
        },
        options
      )) as TranscodeResultByTarget[T]
    }
    if (target === 'mks') {
      const o = options as TranscodeOptionsByTarget['mks'] | undefined
      const m = resolveMksOptions(o)
      const useZlib = o?.compression !== undefined ? o.compression === 'zlib' : m.zlibDefault
      return (await getSharedEncodeWorker().run<Uint8Array>(
        {
          type: 'transcode',
          source: workerSource,
          target: 'mks',
          vobsub: { ...resolveVobSubOptions(o), language: o?.language ?? '' },
          mks: {
            ...m,
            trackName: o?.trackName,
            languageBcp47: o?.languageBcp47,
            isDefault: o?.isDefault ?? true,
            isForced: o?.isForced ?? false,
            useZlib
          },
          overrideWidth,
          overrideHeight
        },
        options
      )) as TranscodeResultByTarget[T]
    }
    return (await getSharedEncodeWorker().run<Uint8Array>(
      {
        type: 'transcode',
        source: workerSource,
        target: 'dvb',
        dvb: resolveDvbOptions(options as TranscodeOptionsByTarget['dvb']),
        overrideWidth,
        overrideHeight
      },
      options
    )) as TranscodeResultByTarget[T]
  }

  await initEncodeWasm()
  throwIfAborted(options?.signal)
  emitProgress(options?.onProgress, 'transcode', 0, 2)
  const wasm = getEncodeWasm()

  let result: unknown
  if (target === 'pgs') {
    const p = resolvePgsOptions(options as TranscodeOptionsByTarget['pgs'])
    if (source.format === 'vobsub') {
      result = wasm.transcodeVobSubToPgs(
        source.idxContent,
        toUint8Array(source.subData),
        p.fpsCode,
        p.matrixCode,
        p.ditherCode,
        p.timelineCode,
        p.strictBluray,
        p.paletteFadeFps,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'mks') {
      result = wasm.transcodeVobSubMksToPgs(
        toUint8Array(source.data),
        p.fpsCode,
        p.matrixCode,
        p.ditherCode,
        p.timelineCode,
        p.strictBluray,
        p.paletteFadeFps,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'dvb') {
      result = wasm.transcodeDvbToPgs(
        toUint8Array(source.data),
        p.fpsCode,
        p.matrixCode,
        p.ditherCode,
        p.timelineCode,
        p.strictBluray,
        p.paletteFadeFps,
        overrideWidth,
        overrideHeight
      )
    } else {
      throw new Error('Source and target format are both "pgs"')
    }
  } else if (target === 'vobsub') {
    const o = options as TranscodeOptionsByTarget['vobsub'] | undefined
    const v = resolveVobSubOptions(o)
    const lang = o?.language ?? ''
    if (source.format === 'pgs') {
      result = extractEncodedVobSub(
        wasm.transcodePgsToVobSub(
          toUint8Array(source.data),
          lang || 'en',
          v.trackIndex,
          v.paletteRgb,
          v.ditherCode,
          v.timelineCode,
          v.allowChgColcon,
          v.evenHeight,
          v.maxSpuBytes,
          overrideWidth,
          overrideHeight
        )
      )
    } else if (source.format === 'mks') {
      result = extractEncodedVobSub(
        wasm.transcodeVobSubMksToVobSub(
          toUint8Array(source.data),
          lang,
          v.trackIndex,
          v.paletteRgb,
          v.ditherCode,
          v.timelineCode,
          v.allowChgColcon,
          v.evenHeight,
          v.maxSpuBytes,
          overrideWidth,
          overrideHeight
        )
      )
    } else if (source.format === 'dvb') {
      result = extractEncodedVobSub(
        wasm.transcodeDvbToVobSub(
          toUint8Array(source.data),
          lang || 'en',
          v.trackIndex,
          v.paletteRgb,
          v.ditherCode,
          v.timelineCode,
          v.allowChgColcon,
          v.evenHeight,
          v.maxSpuBytes,
          overrideWidth,
          overrideHeight
        )
      )
    } else {
      throw new Error('Source and target format are both "vobsub"')
    }
  } else if (target === 'mks') {
    const o = options as TranscodeOptionsByTarget['mks'] | undefined
    const v = resolveVobSubOptions(o)
    const m = resolveMksOptions(o)
    const lang = o?.language ?? ''
    const useZlib = o?.compression !== undefined ? o.compression === 'zlib' : m.zlibDefault
    if (source.format === 'pgs') {
      result = wasm.transcodePgsToMks(
        toUint8Array(source.data),
        lang || 'en',
        o?.trackName,
        o?.languageBcp47,
        o?.isDefault ?? true,
        o?.isForced ?? false,
        useZlib,
        v.paletteRgb,
        v.ditherCode,
        v.timelineCode,
        v.allowChgColcon,
        v.evenHeight,
        v.maxSpuBytes,
        m.muxingApp,
        m.writingApp,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'vobsub') {
      result = wasm.transcodeVobSubToMks(
        source.idxContent,
        toUint8Array(source.subData),
        lang,
        o?.trackName,
        o?.languageBcp47,
        o?.isDefault ?? true,
        o?.isForced ?? false,
        useZlib,
        v.paletteRgb,
        v.ditherCode,
        v.timelineCode,
        v.allowChgColcon,
        v.evenHeight,
        v.maxSpuBytes,
        m.muxingApp,
        m.writingApp,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'dvb') {
      result = wasm.transcodeDvbToMks(
        toUint8Array(source.data),
        lang || 'en',
        o?.trackName,
        o?.languageBcp47,
        o?.isDefault ?? true,
        o?.isForced ?? false,
        useZlib,
        v.paletteRgb,
        v.ditherCode,
        v.timelineCode,
        v.allowChgColcon,
        v.evenHeight,
        v.maxSpuBytes,
        m.muxingApp,
        m.writingApp,
        overrideWidth,
        overrideHeight
      )
    } else {
      throw new Error('Source and target format are both "mks"')
    }
  } else {
    const d = resolveDvbOptions(options as TranscodeOptionsByTarget['dvb'])
    if (source.format === 'pgs') {
      result = wasm.transcodePgsToDvb(
        toUint8Array(source.data),
        d.bitDepth,
        d.framingCode,
        d.pageId,
        d.emitDdsMode,
        d.matrixCode,
        d.ditherCode,
        d.timelineCode,
        d.evenHeight,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'vobsub') {
      result = wasm.transcodeVobSubToDvb(
        source.idxContent,
        toUint8Array(source.subData),
        d.bitDepth,
        d.framingCode,
        d.pageId,
        d.emitDdsMode,
        d.matrixCode,
        d.ditherCode,
        d.timelineCode,
        d.evenHeight,
        overrideWidth,
        overrideHeight
      )
    } else if (source.format === 'mks') {
      result = wasm.transcodeVobSubMksToDvb(
        toUint8Array(source.data),
        d.bitDepth,
        d.framingCode,
        d.pageId,
        d.emitDdsMode,
        d.matrixCode,
        d.ditherCode,
        d.timelineCode,
        d.evenHeight,
        overrideWidth,
        overrideHeight
      )
    } else {
      throw new Error('Source and target format are both "dvb"')
    }
  }

  emitProgress(options?.onProgress, 'finalize', 2, 2)
  return result as TranscodeResultByTarget[T]
}
