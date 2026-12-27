import type {
  DvbRawCuePacket,
  EncodeExecutionOptions,
  EncodedVobSub,
  EncodeProgressEvent,
  RawVobSubTrack
} from './types'
import { createAbortError, throwIfAborted, type NormalizedCue, type NormalizedTextRenderConfig } from './internal'
import {
  getCompiledEncodeWasmModule,
  getEncodeWasmGlueUrl,
  getEncodeWasmUrl,
  setCompiledEncodeWasmModule
} from './wasm'

/** Check whether browser Web Workers can be used for encoding offload. */
export function isEncodeWorkerAvailable(): boolean {
  return typeof Worker !== 'undefined' && typeof window !== 'undefined' && typeof Blob !== 'undefined'
}

export interface WorkerPgsParams {
  screenWidth: number
  screenHeight: number
  fpsCode: number
  matrixCode: number
  ditherCode: number
  timelineCode: number
  strictBluray: boolean
  paletteFadeFps: number
}

export interface WorkerVobSubParams {
  screenWidth: number
  screenHeight: number
  language: string
  trackIndex: number
  paletteRgb?: Uint8Array
  ditherCode: number
  timelineCode: number
  allowChgColcon: boolean
  evenHeight: boolean
  maxSpuBytes: number
}

export interface WorkerMksParams {
  muxingApp: string
  writingApp: string
  zlibDefault: boolean
}

export interface WorkerMksTrackPayload {
  cues: NormalizedCue[]
  vobsub: WorkerVobSubParams
  trackName?: string
  languageBcp47?: string
  isDefault: boolean
  isForced: boolean
  useZlib: boolean
}

export interface WorkerDvbParams {
  screenWidth: number
  screenHeight: number
  bitDepth: number
  framingCode: number
  pageId: number
  emitDdsMode: number
  matrixCode: number
  ditherCode: number
  timelineCode: number
  evenHeight: boolean
}

export type EncodeWorkerRequest =
  | { type: 'init'; wasmUrl: string; glueUrl: string; wasmModule?: WebAssembly.Module }
  | { type: 'encodePgs'; cues: NormalizedCue[]; options: WorkerPgsParams }
  | { type: 'encodeVobSub'; cues: NormalizedCue[]; options: WorkerVobSubParams }
  | { type: 'encodeVobSubRawTrack'; cues: NormalizedCue[]; options: WorkerVobSubParams }
  | { type: 'encodeVobSubMksMulti'; tracks: WorkerMksTrackPayload[]; options: WorkerMksParams }
  | { type: 'encodeDvb'; cues: NormalizedCue[]; options: WorkerDvbParams }
  | { type: 'encodeDvbRawPackets'; cues: NormalizedCue[]; options: WorkerDvbParams }
  | {
      type: 'encodeTextToPgs'
      input: string
      formatCode: number
      fonts: Uint8Array[]
      render: NormalizedTextRenderConfig
      pgs: WorkerPgsParams
    }
  | {
      type: 'encodeTextToVobSub'
      input: string
      formatCode: number
      fonts: Uint8Array[]
      render: NormalizedTextRenderConfig
      vobsub: WorkerVobSubParams
    }
  | {
      type: 'encodeTextToMks'
      input: string
      formatCode: number
      fonts: Uint8Array[]
      render: NormalizedTextRenderConfig
      vobsub: WorkerVobSubParams
      mks: WorkerMksParams
      trackName?: string
      languageBcp47?: string
      isDefault: boolean
      isForced: boolean
      useZlib: boolean
    }
  | {
      type: 'encodeTextToDvb'
      input: string
      formatCode: number
      fonts: Uint8Array[]
      render: NormalizedTextRenderConfig
      dvb: WorkerDvbParams
    }
  | {
      type: 'transcode'
      source:
        | { format: 'pgs'; data: Uint8Array }
        | { format: 'vobsub'; idxContent: string; subData: Uint8Array }
        | { format: 'mks'; data: Uint8Array }
        | { format: 'dvb'; data: Uint8Array }
      target: 'pgs' | 'vobsub' | 'mks' | 'dvb'
      pgs?: WorkerPgsParams
      vobsub?: WorkerVobSubParams
      mks?: WorkerMksParams & {
        trackName?: string
        languageBcp47?: string
        isDefault: boolean
        isForced: boolean
        useZlib: boolean
      }
      dvb?: WorkerDvbParams
      overrideWidth: number
      overrideHeight: number
    }

type EncodeWorkerResponse =
  | { _id: number; type: 'initComplete'; wasmModule?: WebAssembly.Module }
  | { _id: number; type: 'progress'; event: EncodeProgressEvent }
  | { _id: number; type: 'bytes'; data: Uint8Array }
  | { _id: number; type: 'vobsub'; data: EncodedVobSub }
  | { _id: number; type: 'vobsubRawTrack'; data: RawVobSubTrack }
  | { _id: number; type: 'dvbRawPackets'; data: DvbRawCuePacket[] }
  | { _id: number; type: 'error'; message: string }

function createEncodeWorkerScript(): string {
  return `
let wasm = null;

async function compileWasmInWorker(wasmUrl) {
  const response = await fetch(wasmUrl);
  if (!response.ok) {
    throw new Error('Failed to fetch encode WASM (' + response.status + '): ' + wasmUrl);
  }
  if (typeof WebAssembly.compileStreaming === 'function') {
    try {
      return await WebAssembly.compileStreaming(response.clone());
    } catch {
      // Fallback when server lacks application/wasm Content-Type
    }
  }
  return await WebAssembly.compile(await response.arrayBuffer());
}

async function initWasm(wasmUrl, glueUrl, wasmModule) {
  if (wasm) return null;
  const mod = await import(glueUrl);
  if (wasmModule instanceof WebAssembly.Module) {
    await mod.default({ module_or_path: wasmModule });
    wasm = mod;
    return null;
  }
  const compiled = await compileWasmInWorker(wasmUrl);
  await mod.default({ module_or_path: compiled });
  wasm = mod;
  return compiled;
}

function sendProgress(id, phase, completed, total) {
  const safeTotal = Math.max(total, 1);
  const safeCompleted = Math.min(Math.max(completed, 0), safeTotal);
  self.postMessage({
    _id: id,
    type: 'progress',
    event: { phase, completed: safeCompleted, total: safeTotal, ratio: safeCompleted / safeTotal }
  });
}

function addCueRegions(enc, regions) {
  for (const r of regions) {
    if (r.kind === 'indexed') {
      enc.addIndexedRegion(r.x, r.y, r.width, r.height, r.indices, r.paletteRgba);
    } else {
      enc.addRgbaRegion(r.x, r.y, r.width, r.height, r.rgba);
    }
  }
}

function extractEncodedVobSub(res) {
  try {
    return { idx: res.idx, sub: res.sub, palette: res.palette };
  } finally {
    res.free();
  }
}

function extractRawVobSubTrack(res) {
  try {
    const packets = [];
    const count = res.packetCount;
    for (let i = 0; i < count; i++) {
      packets.push({
        startMs: res.getPacketStartMs(i),
        durationMs: res.getPacketDurationMs(i),
        forced: res.getPacketForced(i),
        spu: res.getPacketSpu(i)
      });
    }
    return { codecPrivate: res.codecPrivate, palette: res.palette, language: res.language, packets };
  } finally {
    res.free();
  }
}

function extractDvbRawPackets(res) {
  try {
    const packets = [];
    const count = res.count;
    for (let i = 0; i < count; i++) {
      packets.push({
        ptsMs: res.getPtsMs(i),
        payload: res.getPayload(i),
        segmentsOnly: res.getSegmentsOnly(i)
      });
    }
    return packets;
  } finally {
    res.free();
  }
}

function configureTextEngine(engine, fonts, render) {
  for (const f of fonts) {
    engine.addFontData(f);
  }
  engine.resetRenderOptions();
  engine.setRenderConfig(render.animationFps, render.optimizeSimpleFade);
  engine.clearFallbackFontFamilies();
  for (const fam of render.fallbackFontFamilies) {
    engine.addFallbackFontFamily(fam);
  }
  if (render.defaultStyle) {
    const s = render.defaultStyle;
    engine.setDefaultStyleFont(s.fontName, s.fontSize, s.bold, s.italic, s.underline, s.strikeout);
    engine.setDefaultStyleColors(s.primaryRgba, s.secondaryRgba, s.outlineRgba, s.backRgba);
    engine.setDefaultStyleLayout(
      s.alignment, s.marginL, s.marginR, s.marginV,
      s.borderStyleCode, s.outlineX, s.outlineY, s.shadowX, s.shadowY
    );
    engine.setDefaultStyleTransform(s.scaleX, s.scaleY, s.spacing, s.angleZ);
  }
}

self.onmessage = async function(event) {
  const { _id, ...req } = event.data;
  try {
    switch (req.type) {
      case 'init': {
        const compiled = await initWasm(req.wasmUrl, req.glueUrl, req.wasmModule);
        self.postMessage(
          compiled ? { _id, type: 'initComplete', wasmModule: compiled } : { _id, type: 'initComplete' }
        );
        break;
      }
      case 'encodePgs': {
        const o = req.options;
        const enc = new wasm.WasmPgsEncoder(
          o.screenWidth, o.screenHeight, o.fpsCode, o.matrixCode,
          o.ditherCode, o.timelineCode, o.strictBluray, o.paletteFadeFps
        );
        try {
          const total = Math.max(req.cues.length, 1);
          sendProgress(_id, 'prepare', 0, total);
          for (let i = 0; i < req.cues.length; i++) {
            const c = req.cues[i];
            enc.beginCue(c.startMs, c.endMs, c.forced, c.fadeInMs, c.fadeOutMs);
            addCueRegions(enc, c.regions);
            enc.commitCue();
            sendProgress(_id, 'encode', i + 1, total);
          }
          const data = enc.finish();
          sendProgress(_id, 'finalize', total, total);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } finally {
          enc.free();
        }
        break;
      }
      case 'encodeVobSub':
      case 'encodeVobSubRawTrack': {
        const o = req.options;
        const enc = new wasm.WasmVobSubEncoder(
          o.screenWidth, o.screenHeight, o.language, o.trackIndex,
          o.paletteRgb, o.ditherCode, o.timelineCode, o.allowChgColcon,
          o.evenHeight, o.maxSpuBytes
        );
        try {
          const total = Math.max(req.cues.length, 1);
          sendProgress(_id, 'prepare', 0, total);
          for (let i = 0; i < req.cues.length; i++) {
            const c = req.cues[i];
            enc.beginCue(c.startMs, c.endMs, c.forced);
            addCueRegions(enc, c.regions);
            enc.commitCue();
            sendProgress(_id, 'encode', i + 1, total);
          }
          if (req.type === 'encodeVobSub') {
            const data = extractEncodedVobSub(enc.finish());
            sendProgress(_id, 'finalize', total, total);
            self.postMessage({ _id, type: 'vobsub', data }, [data.sub.buffer, data.palette.buffer]);
          } else {
            const data = extractRawVobSubTrack(enc.finishRawTrack());
            sendProgress(_id, 'finalize', total, total);
            const transfers = [data.palette.buffer, ...data.packets.map((p) => p.spu.buffer)];
            self.postMessage({ _id, type: 'vobsubRawTrack', data }, transfers);
          }
        } finally {
          enc.free();
        }
        break;
      }
      case 'encodeVobSubMksMulti': {
        const mo = req.options;
        const enc = new wasm.WasmMksEncoder(mo.muxingApp, mo.writingApp, mo.zlibDefault);
        try {
          const totalCues = Math.max(req.tracks.reduce((sum, t) => sum + t.cues.length, 0), 1);
          let done = 0;
          sendProgress(_id, 'prepare', 0, totalCues);
          for (const tr of req.tracks) {
            const vo = tr.vobsub;
            enc.beginTrack(
              vo.screenWidth, vo.screenHeight, vo.language, tr.trackName ?? undefined,
              tr.languageBcp47 ?? undefined, tr.isDefault, tr.isForced, tr.useZlib,
              vo.paletteRgb, vo.ditherCode, vo.timelineCode, vo.allowChgColcon,
              vo.evenHeight, vo.maxSpuBytes
            );
            for (const c of tr.cues) {
              enc.beginCue(c.startMs, c.endMs, c.forced);
              addCueRegions(enc, c.regions);
              enc.commitCue();
              done++;
              sendProgress(_id, 'encode', done, totalCues);
            }
            enc.commitTrack();
          }
          const data = enc.finish();
          sendProgress(_id, 'finalize', totalCues, totalCues);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } finally {
          enc.free();
        }
        break;
      }
      case 'encodeDvb':
      case 'encodeDvbRawPackets': {
        const o = req.options;
        const enc = new wasm.WasmDvbEncoder(
          o.screenWidth, o.screenHeight, o.bitDepth, o.framingCode,
          o.pageId, o.emitDdsMode, o.matrixCode, o.ditherCode,
          o.timelineCode, o.evenHeight
        );
        try {
          const total = Math.max(req.cues.length, 1);
          sendProgress(_id, 'prepare', 0, total);
          for (let i = 0; i < req.cues.length; i++) {
            const c = req.cues[i];
            enc.beginCue(c.startMs, c.endMs, c.forced);
            addCueRegions(enc, c.regions);
            enc.commitCue();
            sendProgress(_id, 'encode', i + 1, total);
          }
          if (req.type === 'encodeDvb') {
            const data = enc.finish();
            sendProgress(_id, 'finalize', total, total);
            self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
          } else {
            const data = extractDvbRawPackets(enc.finishRawPackets());
            sendProgress(_id, 'finalize', total, total);
            const transfers = [];
            for (const p of data) {
              transfers.push(p.payload.buffer, p.segmentsOnly.buffer);
            }
            self.postMessage({ _id, type: 'dvbRawPackets', data }, transfers);
          }
        } finally {
          enc.free();
        }
        break;
      }
      case 'encodeTextToPgs': {
        const engine = new wasm.WasmTextSubtitleEngine();
        try {
          sendProgress(_id, 'rasterize', 0, 2);
          configureTextEngine(engine, req.fonts, req.render);
          const p = req.pgs;
          const data = engine.encodeTextToPgs(
            req.input, req.formatCode, p.screenWidth, p.screenHeight,
            p.fpsCode, p.matrixCode, p.ditherCode, p.timelineCode,
            p.strictBluray, p.paletteFadeFps
          );
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } finally {
          engine.free();
        }
        break;
      }
      case 'encodeTextToVobSub': {
        const engine = new wasm.WasmTextSubtitleEngine();
        try {
          sendProgress(_id, 'rasterize', 0, 2);
          configureTextEngine(engine, req.fonts, req.render);
          const v = req.vobsub;
          const data = extractEncodedVobSub(engine.encodeTextToVobSub(
            req.input, req.formatCode, v.screenWidth, v.screenHeight,
            v.language, v.trackIndex, v.paletteRgb, v.ditherCode,
            v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes
          ));
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'vobsub', data }, [data.sub.buffer, data.palette.buffer]);
        } finally {
          engine.free();
        }
        break;
      }
      case 'encodeTextToMks': {
        const engine = new wasm.WasmTextSubtitleEngine();
        try {
          sendProgress(_id, 'rasterize', 0, 2);
          configureTextEngine(engine, req.fonts, req.render);
          const v = req.vobsub;
          const m = req.mks;
          const data = engine.encodeTextToMks(
            req.input, req.formatCode, v.screenWidth, v.screenHeight,
            v.language, req.trackName ?? undefined, req.languageBcp47 ?? undefined,
            req.isDefault, req.isForced, req.useZlib, v.paletteRgb,
            v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight,
            v.maxSpuBytes, m.muxingApp, m.writingApp
          );
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } finally {
          engine.free();
        }
        break;
      }
      case 'encodeTextToDvb': {
        const engine = new wasm.WasmTextSubtitleEngine();
        try {
          sendProgress(_id, 'rasterize', 0, 2);
          configureTextEngine(engine, req.fonts, req.render);
          const d = req.dvb;
          const data = engine.encodeTextToDvb(
            req.input, req.formatCode, d.screenWidth, d.screenHeight,
            d.bitDepth, d.framingCode, d.pageId, d.emitDdsMode,
            d.matrixCode, d.ditherCode, d.timelineCode, d.evenHeight
          );
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } finally {
          engine.free();
        }
        break;
      }
      case 'transcode': {
        sendProgress(_id, 'transcode', 0, 2);
        const s = req.source;
        const ow = req.overrideWidth;
        const oh = req.overrideHeight;
        if (req.target === 'pgs') {
          const p = req.pgs;
          let data;
          if (s.format === 'vobsub') {
            data = wasm.transcodeVobSubToPgs(s.idxContent, s.subData, p.fpsCode, p.matrixCode, p.ditherCode, p.timelineCode, p.strictBluray, p.paletteFadeFps, ow, oh);
          } else if (s.format === 'mks') {
            data = wasm.transcodeVobSubMksToPgs(s.data, p.fpsCode, p.matrixCode, p.ditherCode, p.timelineCode, p.strictBluray, p.paletteFadeFps, ow, oh);
          } else if (s.format === 'dvb') {
            data = wasm.transcodeDvbToPgs(s.data, p.fpsCode, p.matrixCode, p.ditherCode, p.timelineCode, p.strictBluray, p.paletteFadeFps, ow, oh);
          } else {
            throw new Error('Cannot transcode PGS directly to PGS via worker helper');
          }
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } else if (req.target === 'vobsub') {
          const v = req.vobsub;
          let res;
          if (s.format === 'pgs') {
            res = wasm.transcodePgsToVobSub(s.data, v.language, v.trackIndex, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, ow, oh);
          } else if (s.format === 'mks') {
            res = wasm.transcodeVobSubMksToVobSub(s.data, v.language, v.trackIndex, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, ow, oh);
          } else if (s.format === 'dvb') {
            res = wasm.transcodeDvbToVobSub(s.data, v.language, v.trackIndex, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, ow, oh);
          } else {
            throw new Error('Cannot transcode VobSub directly to VobSub via worker helper');
          }
          const data = extractEncodedVobSub(res);
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'vobsub', data }, [data.sub.buffer, data.palette.buffer]);
        } else if (req.target === 'mks') {
          const v = req.vobsub;
          const m = req.mks;
          let data;
          if (s.format === 'pgs') {
            data = wasm.transcodePgsToMks(s.data, v.language, m.trackName ?? undefined, m.languageBcp47 ?? undefined, m.isDefault, m.isForced, m.useZlib, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, m.muxingApp, m.writingApp, ow, oh);
          } else if (s.format === 'vobsub') {
            data = wasm.transcodeVobSubToMks(s.idxContent, s.subData, v.language, m.trackName ?? undefined, m.languageBcp47 ?? undefined, m.isDefault, m.isForced, m.useZlib, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, m.muxingApp, m.writingApp, ow, oh);
          } else if (s.format === 'dvb') {
            data = wasm.transcodeDvbToMks(s.data, v.language, m.trackName ?? undefined, m.languageBcp47 ?? undefined, m.isDefault, m.isForced, m.useZlib, v.paletteRgb, v.ditherCode, v.timelineCode, v.allowChgColcon, v.evenHeight, v.maxSpuBytes, m.muxingApp, m.writingApp, ow, oh);
          } else {
            throw new Error('Cannot transcode MKS directly to MKS via worker helper');
          }
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        } else if (req.target === 'dvb') {
          const d = req.dvb;
          let data;
          if (s.format === 'pgs') {
            data = wasm.transcodePgsToDvb(s.data, d.bitDepth, d.framingCode, d.pageId, d.emitDdsMode, d.matrixCode, d.ditherCode, d.timelineCode, d.evenHeight, ow, oh);
          } else if (s.format === 'vobsub') {
            data = wasm.transcodeVobSubToDvb(s.idxContent, s.subData, d.bitDepth, d.framingCode, d.pageId, d.emitDdsMode, d.matrixCode, d.ditherCode, d.timelineCode, d.evenHeight, ow, oh);
          } else if (s.format === 'mks') {
            data = wasm.transcodeVobSubMksToDvb(s.data, d.bitDepth, d.framingCode, d.pageId, d.emitDdsMode, d.matrixCode, d.ditherCode, d.timelineCode, d.evenHeight, ow, oh);
          } else {
            throw new Error('Cannot transcode DVB directly to DVB via worker helper');
          }
          sendProgress(_id, 'finalize', 2, 2);
          self.postMessage({ _id, type: 'bytes', data }, [data.buffer]);
        }
        break;
      }
      default:
        throw new Error('Unknown encode worker request type: ' + req.type);
    }
  } catch (err) {
    self.postMessage({ _id, type: 'error', message: err instanceof Error ? err.message : String(err) });
  }
};`
}

interface PendingJob {
  worker: Worker
  resolve: (value: unknown) => void
  reject: (error: Error) => void
  onProgress?: (event: EncodeProgressEvent) => void
  cleanup?: () => void
}

interface InitState {
  worker: Worker | null
  promise: Promise<Worker>
  resetError: Error | null
}

/**
 * Reusable Web Worker host for offloading `libbitsub/encode` tasks off the main thread.
 * Supports `onProgress` events and immediate `AbortSignal` cancellation.
 */
export class SubtitleEncoderWorker {
  private worker: Worker | null = null
  private activeInit: InitState | null = null
  private lastResetError: Error | null = null
  private nextId = 0
  private pending = new Map<number, PendingJob>()
  private readonly wasmUrl?: string
  private readonly glueUrl?: string
  private cachedWasmModule: WebAssembly.Module | null

  constructor(options?: { wasmUrl?: string; glueUrl?: string; wasmModule?: WebAssembly.Module }) {
    this.wasmUrl = options?.wasmUrl
    this.glueUrl = options?.glueUrl
    this.cachedWasmModule = options?.wasmModule ?? null
  }

  /** Whether a browser Web Worker can be spawned in the current runtime. */
  static isAvailable(): boolean {
    return isEncodeWorkerAvailable()
  }

  /** Whether the underlying worker is initialized and ready. */
  get isReady(): boolean {
    return this.worker !== null
  }

  /** Spawn and initialize the WASM encoder inside the worker. */
  async ready(): Promise<void> {
    await this.ensureWorker()
  }

  private ensureWorker(): Promise<Worker> {
    if (this.worker) return Promise.resolve(this.worker)
    if (this.activeInit) return this.activeInit.promise
    if (!isEncodeWorkerAvailable()) {
      return Promise.reject(new Error('Web Workers are not available in this environment'))
    }

    const state: InitState = {
      worker: null,
      promise: undefined as unknown as Promise<Worker>,
      resetError: null
    }
    this.activeInit = state
    const promise = this.spawnWorker(state)
    state.promise = promise
    return promise
  }

  private awaitWorkerWithSignal(signal?: AbortSignal): Promise<Worker> {
    throwIfAborted(signal)
    if (this.worker) return Promise.resolve(this.worker)

    const initPromise = this.ensureWorker()
    if (!signal) return initPromise

    return new Promise<Worker>((resolve, reject) => {
      let settled = false

      const onAbort = () => {
        if (settled) return
        settled = true
        reject(createAbortError(signal.reason))
      }

      signal.addEventListener('abort', onAbort, { once: true })

      initPromise.then(
        (worker) => {
          signal.removeEventListener('abort', onAbort)
          if (settled) return
          settled = true
          if (signal.aborted) {
            reject(createAbortError(signal.reason))
            return
          }
          resolve(worker)
        },
        (err) => {
          signal.removeEventListener('abort', onAbort)
          if (settled) return
          settled = true
          if (signal.aborted) {
            reject(createAbortError(signal.reason))
            return
          }
          reject(err)
        }
      )
    })
  }

  private async spawnWorker(state: InitState): Promise<Worker> {
    const blob = new Blob([createEncodeWorkerScript()], { type: 'application/javascript' })
    const blobUrl = URL.createObjectURL(blob)
    let worker: Worker
    try {
      worker = new Worker(blobUrl, { type: 'module' })
    } catch (error) {
      URL.revokeObjectURL(blobUrl)
      if (this.activeInit === state) {
        this.activeInit = null
      }
      throw error instanceof Error ? error : new Error(String(error))
    }

    state.worker = worker

    worker.onmessage = (event: MessageEvent<EncodeWorkerResponse>) => {
      if (worker !== this.worker && worker !== this.activeInit?.worker) return
      const msg = event.data
      if (!msg || typeof msg._id !== 'number') return
      const job = this.pending.get(msg._id)
      if (!job || job.worker !== worker) return

      if (msg.type === 'progress') {
        job.onProgress?.(msg.event)
        return
      }

      this.pending.delete(msg._id)
      job.cleanup?.()

      if (msg.type === 'error') {
        job.reject(new Error(msg.message))
      } else if (msg.type === 'initComplete') {
        if (msg.wasmModule instanceof WebAssembly.Module) {
          this.cachedWasmModule = msg.wasmModule
          if (!this.wasmUrl) {
            setCompiledEncodeWasmModule(msg.wasmModule)
          }
        }
        job.resolve(undefined)
      } else {
        job.resolve(msg.data)
      }
    }

    worker.onerror = (event) => {
      if (worker !== this.worker && worker !== this.activeInit?.worker) return
      const err = event instanceof ErrorEvent ? new Error(event.message) : new Error(String(event))
      this.failAndReset(err, worker)
    }

    try {
      const precompiled = this.cachedWasmModule ?? (!this.wasmUrl ? getCompiledEncodeWasmModule() : null)
      await this.dispatchOnWorker(worker, {
        type: 'init',
        wasmUrl: this.wasmUrl ?? getEncodeWasmUrl(),
        glueUrl: this.glueUrl ?? getEncodeWasmGlueUrl(),
        ...(precompiled ? { wasmModule: precompiled } : {})
      })
      if (this.activeInit !== state) {
        throw state.resetError ?? new Error('SubtitleEncoderWorker disposed')
      }
      this.worker = worker
      this.activeInit = null
      return worker
    } catch (error) {
      const err = error instanceof Error ? error : new Error(String(error))
      if (this.activeInit === state) {
        this.failAndReset(err, worker)
      }
      throw state.resetError ?? err
    } finally {
      URL.revokeObjectURL(blobUrl)
    }
  }

  private terminateWorker(w: Worker): void {
    w.onmessage = null
    w.onerror = null
    try {
      w.terminate()
    } catch {}
  }

  private failAndReset(error: Error, targetWorker?: Worker): void {
    if (targetWorker) {
      const isCurrentWorker = targetWorker === this.worker
      const isInitializingWorker = targetWorker === this.activeInit?.worker
      if (!isCurrentWorker && !isInitializingWorker) {
        this.terminateWorker(targetWorker)
        for (const [id, job] of this.pending) {
          if (job.worker === targetWorker) {
            this.pending.delete(id)
            job.cleanup?.()
            job.reject(error)
          }
        }
        return
      }
    }

    const activeWorker = this.worker
    const initState = this.activeInit
    this.worker = null
    this.activeInit = null
    this.lastResetError = error

    if (initState) {
      initState.resetError ??= error
    }

    const workersToTerminate = new Set<Worker>()
    if (targetWorker) workersToTerminate.add(targetWorker)
    if (activeWorker) workersToTerminate.add(activeWorker)
    if (initState?.worker) workersToTerminate.add(initState.worker)

    for (const w of workersToTerminate) {
      this.terminateWorker(w)
    }

    for (const [id, job] of this.pending) {
      if (!targetWorker || workersToTerminate.has(job.worker)) {
        this.pending.delete(id)
        job.cleanup?.()
        job.reject(error)
      }
    }
  }

  private abortWorkerAndRejectAllPending(reason: unknown, targetWorker: Worker): void {
    this.failAndReset(createAbortError(reason), targetWorker)
  }

  private dispatchOnWorker<T>(
    worker: Worker,
    request: EncodeWorkerRequest,
    exec?: Pick<EncodeExecutionOptions, 'onProgress' | 'signal'> & { transfer?: Transferable[] }
  ): Promise<T> {
    throwIfAborted(exec?.signal)

    return new Promise<T>((resolve, reject) => {
      const id = ++this.nextId

      const onAbort = () => {
        if (!this.pending.has(id)) return
        this.abortWorkerAndRejectAllPending(exec?.signal?.reason, worker)
      }

      const cleanup = () => {
        exec?.signal?.removeEventListener('abort', onAbort)
      }

      if (exec?.signal) {
        exec.signal.addEventListener('abort', onAbort, { once: true })
      }

      this.pending.set(id, {
        worker,
        resolve: resolve as (value: unknown) => void,
        reject,
        onProgress: exec?.onProgress,
        cleanup
      })

      try {
        const payload = { ...request, _id: id }
        if (exec?.transfer && exec.transfer.length > 0) {
          worker.postMessage(payload, exec.transfer)
        } else {
          worker.postMessage(payload)
        }
      } catch (error) {
        this.pending.delete(id)
        cleanup()
        reject(error instanceof Error ? error : new Error(String(error)))
      }
    })
  }

  /** Execute a structured encode/transcode job inside this worker. */
  run<T>(
    request: EncodeWorkerRequest,
    exec?: Pick<EncodeExecutionOptions, 'onProgress' | 'signal'> & { transfer?: Transferable[] }
  ): Promise<T> {
    try {
      throwIfAborted(exec?.signal)
    } catch (err) {
      return Promise.reject(err)
    }
    if (this.worker) {
      return this.dispatchOnWorker<T>(this.worker, request, exec)
    }
    return this.awaitWorkerWithSignal(exec?.signal).then((worker) => {
      if (this.worker !== worker) {
        throw this.lastResetError ?? new Error('SubtitleEncoderWorker disposed')
      }
      return this.dispatchOnWorker<T>(worker, request, exec)
    })
  }

  /** Terminate the worker and reject any in-flight jobs. */
  dispose(): void {
    this.failAndReset(new Error('SubtitleEncoderWorker disposed'))
  }
}

let sharedEncodeWorker: SubtitleEncoderWorker | null = null

/** Get or create the shared `SubtitleEncoderWorker` used when `{ useWorker: true }` is passed. */
export function getSharedEncodeWorker(): SubtitleEncoderWorker {
  sharedEncodeWorker ??= new SubtitleEncoderWorker()
  return sharedEncodeWorker
}

/** Dispose the shared `SubtitleEncoderWorker` if one has been created. */
export function disposeSharedEncodeWorker(): void {
  sharedEncodeWorker?.dispose()
  sharedEncodeWorker = null
}
