import type { WorkerRequest, WorkerResponse } from './types'
import { getWasmGlueUrl, getWasmUrl } from './wasm'

let sharedWorker: Worker | null = null
let workerInitPromise: Promise<Worker> | null = null
let messageId = 0

const pendingCallbacks = new Map<
  number,
  {
    worker: Worker
    requestType: WorkerRequest['type']
    resolve: (response: WorkerResponse) => void
    reject: (error: Error) => void
  }
>()

/** Check if Web Workers are available. */
export function isWorkerAvailable(): boolean {
  return typeof Worker !== 'undefined' && typeof window !== 'undefined' && typeof Blob !== 'undefined'
}

export function createWorkerScript(): string {
  return `
let wasmModule = null;
let wasmMemory = null;
const pgsParsers = new Map();
const dvbParsers = new Map();
const vobSubParsers = new Map();
const offscreenSurfaces = new Map();
const sessionEpochs = new Map();
const OFFSCREEN_CACHE_MAX_FRAMES = 16;
const OFFSCREEN_CACHE_MAX_BYTES = 32 * 1024 * 1024;

function freeWasm(handle) {
    if (handle && typeof handle.free === 'function') {
        handle.free();
    }
}

function createAndRegisterParser(map, sessionId, ParserCtor, loadFn) {
    const parser = new ParserCtor();
    try {
        const result = loadFn(parser);
        map.set(sessionId, parser);
        return { parser, result };
    } catch (error) {
        freeWasm(parser);
        throw error;
    }
}

function checkAndUpdateEpoch(sessionId, epoch) {
    if (epoch === undefined) return true;
    const current = sessionEpochs.get(sessionId) || 0;
    if (epoch < current) return false;
    if (epoch > current) sessionEpochs.set(sessionId, epoch);
    return true;
}

function buildPgsMetadata(parser) {
    return {
        format: 'pgs',
        cueCount: parser.count,
        screenWidth: parser.screenWidth || 0,
        screenHeight: parser.screenHeight || 0
    };
}

function buildDvbMetadata(parser) {
    return {
        format: 'dvb',
        cueCount: parser.count,
        screenWidth: parser.screenWidth || 0,
        screenHeight: parser.screenHeight || 0
    };
}

function buildVobSubMetadata(parser) {
    return {
        format: 'vobsub',
        cueCount: parser.count,
        screenWidth: parser.screenWidth || 0,
        screenHeight: parser.screenHeight || 0,
        language: parser.language || '',
        trackId: parser.trackId || '',
        hasIdxMetadata: !!parser.hasIdxMetadata
    };
}

function releaseCachedOffscreenEntry(entry) {
    if (!entry || !entry.compositions) return;
    for (const comp of entry.compositions) {
        if (comp && comp.canvas) {
            comp.canvas.width = 0;
            comp.canvas.height = 0;
        }
    }
}

function clearOffscreenSurfaceCache(sessionId) {
    const surface = offscreenSurfaces.get(sessionId);
    if (!surface || !surface.frameCache) return;
    for (const entry of surface.frameCache.values()) {
        releaseCachedOffscreenEntry(entry);
    }
    surface.frameCache.clear();
    surface.frameCacheBytes = 0;
}

function getOffscreenCachedFrame(surface, key) {
    if (!surface.frameCache) return undefined;
    const entry = surface.frameCache.get(key);
    if (entry === undefined) return undefined;
    surface.frameCache.delete(key);
    surface.frameCache.set(key, entry);
    return entry;
}

function setOffscreenCachedFrame(surface, key, entry) {
    if (!surface.frameCache || entry.bytes > OFFSCREEN_CACHE_MAX_BYTES) return;
    const existing = surface.frameCache.get(key);
    if (existing) {
        surface.frameCacheBytes -= existing.bytes;
        releaseCachedOffscreenEntry(existing);
        surface.frameCache.delete(key);
    }
    surface.frameCache.set(key, entry);
    surface.frameCacheBytes += entry.bytes;
    while (
        surface.frameCache.size > OFFSCREEN_CACHE_MAX_FRAMES ||
        (surface.frameCache.size > 1 && surface.frameCacheBytes > OFFSCREEN_CACHE_MAX_BYTES)
    ) {
        const oldestKey = surface.frameCache.keys().next().value;
        if (oldestKey === undefined) break;
        const oldest = surface.frameCache.get(oldestKey);
        surface.frameCache.delete(oldestKey);
        if (oldest) {
            surface.frameCacheBytes -= oldest.bytes;
            releaseCachedOffscreenEntry(oldest);
        }
    }
}

function detachOffscreenSurface(sessionId) {
    clearOffscreenSurfaceCache(sessionId);
    const surface = offscreenSurfaces.get(sessionId);
    if (surface && surface.buffer) {
        surface.buffer.width = 0;
        surface.buffer.height = 0;
    }
    offscreenSurfaces.delete(sessionId);
}

function disposeSession(sessionId) {
    const pgsParser = pgsParsers.get(sessionId);
    if (pgsParser) {
        freeWasm(pgsParser);
        pgsParsers.delete(sessionId);
    }
    const dvbParser = dvbParsers.get(sessionId);
    if (dvbParser) {
        freeWasm(dvbParser);
        dvbParsers.delete(sessionId);
    }
    const vobSubParser = vobSubParsers.get(sessionId);
    if (vobSubParser) {
        freeWasm(vobSubParser);
        vobSubParsers.delete(sessionId);
    }
    sessionEpochs.delete(sessionId);
    detachOffscreenSurface(sessionId);
}

function getCompositionBounds(compositions) {
    if (!compositions || compositions.length === 0) return null;
    let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
    for (const comp of compositions) {
        minX = Math.min(minX, comp.x);
        minY = Math.min(minY, comp.y);
        maxX = Math.max(maxX, comp.x + comp.width);
        maxY = Math.max(maxY, comp.y + comp.height);
    }
    if (!Number.isFinite(minX) || !Number.isFinite(minY)) return null;
    return { x: minX, y: minY, width: Math.max(0, maxX - minX), height: Math.max(0, maxY - minY) };
}

function computeOffscreenLayout(frame, canvasWidth, canvasHeight, settings) {
    const safeDataWidth = frame.width > 0 ? frame.width : canvasWidth;
    const safeDataHeight = frame.height > 0 ? frame.height : canvasHeight;
    const stretchScaleX = canvasWidth / safeDataWidth;
    const stretchScaleY = canvasHeight / safeDataHeight;
    const bounds = getCompositionBounds(frame.compositions) || {
        x: 0, y: 0, width: safeDataWidth, height: safeDataHeight
    };

    const scale = settings.scale;
    const aspectMode = settings.aspectMode;
    const verticalOffset = settings.verticalOffset;
    const horizontalOffset = settings.horizontalOffset;
    const horizontalAlign = settings.horizontalAlign;
    const bottomPadding = settings.bottomPadding;
    const safeArea = settings.safeArea;
    const opacity = settings.opacity;

    let baseScaleX = stretchScaleX;
    let baseScaleY = stretchScaleY;
    let frameShiftX = 0;
    let frameShiftY = 0;

    if (aspectMode !== 'stretch') {
        const uniformScale = aspectMode === 'cover'
            ? Math.max(stretchScaleX, stretchScaleY)
            : Math.min(stretchScaleX, stretchScaleY);
        baseScaleX = uniformScale;
        baseScaleY = uniformScale;
        frameShiftX = (canvasWidth - safeDataWidth * uniformScale) / 2;
        frameShiftY = (canvasHeight - safeDataHeight * uniformScale) / 2;
    }

    const anchorX = horizontalAlign === 'left'
        ? bounds.x
        : horizontalAlign === 'right'
            ? bounds.x + bounds.width
            : bounds.x + bounds.width / 2;
    const anchorY = bounds.y + bounds.height;

    const scaleX = baseScaleX * scale;
    const scaleY = baseScaleY * scale;
    const anchorShiftX = frameShiftX + anchorX * baseScaleX * (1 - scale);
    const anchorShiftY = frameShiftY + anchorY * baseScaleY * (1 - scale);

    let shiftX = anchorShiftX + (horizontalOffset / 100) * canvasWidth;
    let shiftY = anchorShiftY + (verticalOffset / 100) * canvasHeight;
    shiftY -= (bottomPadding / 100) * canvasHeight;

    const safeX = (safeArea / 100) * canvasWidth;
    const safeY = (safeArea / 100) * canvasHeight;
    const finalMinX = bounds.x * scaleX + shiftX;
    const finalMinY = bounds.y * scaleY + shiftY;
    const finalMaxX = (bounds.x + bounds.width) * scaleX + shiftX;
    const finalMaxY = (bounds.y + bounds.height) * scaleY + shiftY;

    if (finalMinX < safeX) shiftX += safeX - finalMinX;
    if (finalMaxX > canvasWidth - safeX) shiftX -= finalMaxX - (canvasWidth - safeX);
    if (finalMinY < safeY) shiftY += safeY - finalMinY;
    if (finalMaxY > canvasHeight - safeY) shiftY -= finalMaxY - (canvasHeight - safeY);

    return { scaleX, scaleY, shiftX, shiftY, opacity };
}

function getZeroCopyWasmImageData(ptr, len, width, height, fallbackGetRgba) {
    const expected = width * height * 4;
    if (
        wasmMemory &&
        ptr > 0 &&
        len === expected &&
        wasmMemory.buffer instanceof ArrayBuffer &&
        ptr + len <= wasmMemory.buffer.byteLength
    ) {
        // Zero-copy view directly into WASM linear memory. Must be consumed
        // synchronously before any further WASM allocation or frame.free().
        const view = new Uint8ClampedArray(wasmMemory.buffer, ptr, len);
        return new ImageData(view, width, height);
    }
    const rgba = fallbackGetRgba();
    if (!rgba || rgba.length !== expected) return null;
    const clamped = rgba instanceof Uint8ClampedArray
        ? rgba
        : new Uint8ClampedArray(rgba.buffer, rgba.byteOffset, rgba.byteLength);
    return new ImageData(clamped, width, height);
}

function displaySettingsEqual(a, b) {
    if (!a || !b) return false;
    return (
        a.scale === b.scale &&
        a.aspectMode === b.aspectMode &&
        a.verticalOffset === b.verticalOffset &&
        a.horizontalOffset === b.horizontalOffset &&
        a.horizontalAlign === b.horizontalAlign &&
        a.bottomPadding === b.bottomPadding &&
        a.safeArea === b.safeArea &&
        a.opacity === b.opacity
    );
}

function clearOffscreenSurface(surface) {
    if (surface.needsFullClear) {
        surface.ctx.clearRect(0, 0, surface.canvas.width, surface.canvas.height);
        surface.needsFullClear = false;
        surface.lastDirtyRect = null;
    } else if (surface.lastDirtyRect) {
        const d = surface.lastDirtyRect;
        surface.ctx.clearRect(d.x, d.y, d.width, d.height);
        surface.lastDirtyRect = null;
    }
}

function drawSurfaceBufferGrowOnly(surface, imageData, width, height, dx, dy, dw, dh) {
    const buf = surface.buffer;
    if (buf.width < width) {
        buf.width = width <= 1 ? width : (width + 255) & ~255;
    }
    if (buf.height < height) {
        buf.height = height <= 1 ? height : (height + 255) & ~255;
    }
    surface.bufferCtx.putImageData(imageData, 0, 0);
    // Clear 2px right/bottom border outside (width, height) to prevent bilinear bleed.
    if (width < buf.width) {
        const rightPad = Math.min(2, buf.width - width);
        surface.bufferCtx.clearRect(width, 0, rightPad, Math.min(height + 2, buf.height));
    }
    if (height < buf.height) {
        const bottomPad = Math.min(2, buf.height - height);
        surface.bufferCtx.clearRect(0, height, Math.min(width + 2, buf.width), bottomPad);
    }
    surface.ctx.drawImage(buf, 0, 0, width, height, dx, dy, dw, dh);
}

function presentCachedEntryToOffscreen(surface, entry, canvasWidth, canvasHeight, settings) {
    const ctx = surface.ctx;
    const canvas = surface.canvas;
    let resized = false;
    if (canvas.width !== canvasWidth) {
        canvas.width = canvasWidth;
        resized = true;
    }
    if (canvas.height !== canvasHeight) {
        canvas.height = canvasHeight;
        resized = true;
    }
    if (resized || !displaySettingsEqual(surface.lastSettings, settings)) {
        surface.needsFullClear = true;
        surface.lastDirtyRect = null;
        surface.lastSettings = settings;
    }

    clearOffscreenSurface(surface);

    if (!entry || !entry.compositions || entry.compositions.length === 0) {
        return {
            status: entry ? 'empty' : 'cleared',
            width: entry?.width || 0,
            height: entry?.height || 0,
            compositionCount: 0,
            bounds: null
        };
    }

    const layout = computeOffscreenLayout(entry, canvas.width, canvas.height, settings);
    ctx.save();
    ctx.globalAlpha = layout.opacity;

    let dirtyMinX = Infinity;
    let dirtyMinY = Infinity;
    let dirtyMaxX = -Infinity;
    let dirtyMaxY = -Infinity;

    for (const comp of entry.compositions) {
        const scaledWidth = comp.width * layout.scaleX;
        const scaledHeight = comp.height * layout.scaleY;
        const adjustedX = comp.x * layout.scaleX + layout.shiftX;
        const adjustedY = comp.y * layout.scaleY + layout.shiftY;
        ctx.drawImage(comp.canvas, adjustedX, adjustedY, scaledWidth, scaledHeight);

        const x0 = Math.min(adjustedX, adjustedX + scaledWidth);
        const y0 = Math.min(adjustedY, adjustedY + scaledHeight);
        const x1 = Math.max(adjustedX, adjustedX + scaledWidth);
        const y1 = Math.max(adjustedY, adjustedY + scaledHeight);
        if (x0 < dirtyMinX) dirtyMinX = x0;
        if (y0 < dirtyMinY) dirtyMinY = y0;
        if (x1 > dirtyMaxX) dirtyMaxX = x1;
        if (y1 > dirtyMaxY) dirtyMaxY = y1;
    }

    ctx.restore();
    if (dirtyMaxX > dirtyMinX && dirtyMaxY > dirtyMinY) {
        const cx = Math.max(0, Math.floor(dirtyMinX) - 4);
        const cy = Math.max(0, Math.floor(dirtyMinY) - 4);
        const cx2 = Math.min(canvas.width, Math.ceil(dirtyMaxX) + 4);
        const cy2 = Math.min(canvas.height, Math.ceil(dirtyMaxY) + 4);
        if (cx2 > cx && cy2 > cy) {
            surface.lastDirtyRect = { x: cx, y: cy, width: cx2 - cx, height: cy2 - cy };
        }
    }
    return {
        status: 'rendered',
        width: entry.width,
        height: entry.height,
        compositionCount: entry.compositions.length,
        bounds: entry.bounds
    };
}

function presentWasmFrameToOffscreen(surface, cacheKey, rendered, isVobSub, renderIssue, canvasWidth, canvasHeight, settings) {
    try {
        const frameWidth = isVobSub ? rendered.screenWidth : rendered.width;
        const frameHeight = isVobSub ? rendered.screenHeight : rendered.height;
        const compMeta = [];
        let totalBytes = 0;

        if (isVobSub) {
            const width = rendered.width;
            const height = rendered.height;
            const len = typeof rendered.getRgbaLen === 'function' ? rendered.getRgbaLen() : width * height * 4;
            if (width > 0 && height > 0 && len === width * height * 4) {
                const ptr = typeof rendered.getRgbaPtr === 'function' ? rendered.getRgbaPtr() : 0;
                compMeta.push({
                    index: 0,
                    x: rendered.x,
                    y: rendered.y,
                    width,
                    height,
                    ptr,
                    len
                });
                totalBytes += len;
            }
        } else {
            const count = rendered.compositionCount;
            for (let i = 0; i < count; i++) {
                const width = rendered.getCompositionWidth(i);
                const height = rendered.getCompositionHeight(i);
                const len = typeof rendered.getCompositionRgbaLen === 'function'
                    ? rendered.getCompositionRgbaLen(i)
                    : width * height * 4;
                if (width > 0 && height > 0 && len === width * height * 4) {
                    const ptr = typeof rendered.getCompositionRgbaPtr === 'function'
                        ? rendered.getCompositionRgbaPtr(i)
                        : 0;
                    compMeta.push({
                        index: i,
                        x: rendered.getCompositionX(i),
                        y: rendered.getCompositionY(i),
                        width,
                        height,
                        ptr,
                        len
                    });
                    totalBytes += len;
                }
            }
        }

        if (compMeta.length === 0) {
            const emptyEntry = {
                width: frameWidth,
                height: frameHeight,
                compositions: [],
                bounds: null,
                bytes: 0
            };
            if (!renderIssue) {
                setOffscreenCachedFrame(surface, cacheKey, emptyEntry);
            }
            return presentCachedEntryToOffscreen(surface, emptyEntry, canvasWidth, canvasHeight, settings);
        }

        if (!renderIssue && totalBytes <= OFFSCREEN_CACHE_MAX_BYTES) {
            const cachedComps = [];
            let allUploaded = true;
            for (const m of compMeta) {
                const imageData = getZeroCopyWasmImageData(
                    m.ptr,
                    m.len,
                    m.width,
                    m.height,
                    () => (isVobSub ? rendered.getRgba() : rendered.getCompositionRgba(m.index))
                );
                if (!imageData) continue;
                const compCanvas = new OffscreenCanvas(m.width, m.height);
                const compCtx = compCanvas.getContext('2d', { alpha: true });
                if (!compCtx) {
                    compCanvas.width = 0;
                    compCanvas.height = 0;
                    allUploaded = false;
                    break;
                }
                compCtx.putImageData(imageData, 0, 0);
                cachedComps.push({
                    canvas: compCanvas,
                    x: m.x,
                    y: m.y,
                    width: m.width,
                    height: m.height,
                    bytes: m.len
                });
            }
            if (allUploaded) {
                const entry = {
                    width: frameWidth,
                    height: frameHeight,
                    compositions: cachedComps,
                    bounds: getCompositionBounds(cachedComps),
                    bytes: totalBytes
                };
                setOffscreenCachedFrame(surface, cacheKey, entry);
                return presentCachedEntryToOffscreen(surface, entry, canvasWidth, canvasHeight, settings);
            }
            for (const comp of cachedComps) {
                comp.canvas.width = 0;
                comp.canvas.height = 0;
            }
        }

        const ctx = surface.ctx;
        const canvas = surface.canvas;
        let resized = false;
        if (canvas.width !== canvasWidth) {
            canvas.width = canvasWidth;
            resized = true;
        }
        if (canvas.height !== canvasHeight) {
            canvas.height = canvasHeight;
            resized = true;
        }
        if (resized || !displaySettingsEqual(surface.lastSettings, settings)) {
            surface.needsFullClear = true;
            surface.lastDirtyRect = null;
            surface.lastSettings = settings;
        }
        clearOffscreenSurface(surface);

        const layoutFrame = { width: frameWidth, height: frameHeight, compositions: compMeta };
        const layout = computeOffscreenLayout(layoutFrame, canvas.width, canvas.height, settings);
        ctx.save();
        ctx.globalAlpha = layout.opacity;
        let dirtyMinX = Infinity;
        let dirtyMinY = Infinity;
        let dirtyMaxX = -Infinity;
        let dirtyMaxY = -Infinity;
        for (const m of compMeta) {
            const imageData = getZeroCopyWasmImageData(
                m.ptr,
                m.len,
                m.width,
                m.height,
                () => (isVobSub ? rendered.getRgba() : rendered.getCompositionRgba(m.index))
            );
            if (!imageData) continue;
            const scaledWidth = m.width * layout.scaleX;
            const scaledHeight = m.height * layout.scaleY;
            const adjustedX = m.x * layout.scaleX + layout.shiftX;
            const adjustedY = m.y * layout.scaleY + layout.shiftY;
            drawSurfaceBufferGrowOnly(surface, imageData, m.width, m.height, adjustedX, adjustedY, scaledWidth, scaledHeight);

            const x0 = Math.min(adjustedX, adjustedX + scaledWidth);
            const y0 = Math.min(adjustedY, adjustedY + scaledHeight);
            const x1 = Math.max(adjustedX, adjustedX + scaledWidth);
            const y1 = Math.max(adjustedY, adjustedY + scaledHeight);
            if (x0 < dirtyMinX) dirtyMinX = x0;
            if (y0 < dirtyMinY) dirtyMinY = y0;
            if (x1 > dirtyMaxX) dirtyMaxX = x1;
            if (y1 > dirtyMaxY) dirtyMaxY = y1;
        }
        ctx.restore();
        if (dirtyMaxX > dirtyMinX && dirtyMaxY > dirtyMinY) {
            const cx = Math.max(0, Math.floor(dirtyMinX) - 4);
            const cy = Math.max(0, Math.floor(dirtyMinY) - 4);
            const cx2 = Math.min(canvas.width, Math.ceil(dirtyMaxX) + 4);
            const cy2 = Math.min(canvas.height, Math.ceil(dirtyMaxY) + 4);
            if (cx2 > cx && cy2 > cy) {
                surface.lastDirtyRect = { x: cx, y: cy, width: cx2 - cx, height: cy2 - cy };
            }
        }
        return {
            status: 'rendered',
            width: frameWidth,
            height: frameHeight,
            compositionCount: compMeta.length,
            bounds: getCompositionBounds(compMeta)
        };
    } finally {
        freeWasm(rendered);
    }
}

async function initWasm(wasmUrl, glueUrl) {
    if (wasmModule) return;

    let jsGlueUrl = glueUrl;
    if (!jsGlueUrl) {
        const derivedUrl = new URL(wasmUrl);
        derivedUrl.pathname = derivedUrl.pathname.replace(/_bg\.wasm$/, '.js');
        jsGlueUrl = derivedUrl.href;
    }
    const mod = await import(jsGlueUrl);
    const wasmExports = await mod.default({ module_or_path: wasmUrl });
    wasmModule = mod;
    wasmMemory = wasmExports && wasmExports.memory ? wasmExports.memory : null;
}

function convertFrame(frame, isVobSub) {
    try {
        const compositions = [];
        if (isVobSub) {
            const width = frame.width;
            const height = frame.height;
            if (width > 0 && height > 0) {
                const rgba = frame.getRgba();
                if (rgba.length === width * height * 4) {
                    compositions.push({ rgba, x: frame.x, y: frame.y, width, height });
                }
            }
            return { width: frame.screenWidth, height: frame.screenHeight, compositions, preTrimmed: true };
        }

        const count = typeof frame.getCompositionCount === 'function' ? frame.getCompositionCount() : frame.compositionCount;
        for (let i = 0; i < count; i++) {
            const width = frame.getCompositionWidth(i);
            const height = frame.getCompositionHeight(i);
            if (width === 0 || height === 0) continue;
            const rgba = frame.getCompositionRgba(i);
            if (rgba.length === width * height * 4) {
                compositions.push({
                    rgba,
                    x: frame.getCompositionX(i),
                    y: frame.getCompositionY(i),
                    width,
                    height
                });
            }
        }

        return { width: frame.width, height: frame.height, compositions, preTrimmed: true };
    } finally {
        freeWasm(frame);
    }
}

function postResponse(response, transfer, id) {
    if (id !== undefined) response._id = id;
    self.postMessage(response, transfer && transfer.length > 0 ? transfer : undefined);
}

self.onmessage = async function(event) {
    const { _id, ...request } = event.data;

    try {
        switch (request.type) {
            case 'init': {
                await initWasm(request.wasmUrl, request.glueUrl);
                postResponse({ type: 'initComplete', success: true }, [], _id);
                break;
            }
            case 'loadPgs': {
                disposeSession(request.sessionId);
                const { result } = createAndRegisterParser(pgsParsers, request.sessionId, wasmModule.PgsParser, (parser) => {
                    const count = parser.parse(new Uint8Array(request.data));
                    const timestamps = parser.getTimestamps();
                    const metadata = buildPgsMetadata(parser);
                    return { count, timestamps, metadata };
                });
                postResponse(
                    { type: 'pgsLoaded', count: result.count, byteLength: request.data.byteLength, metadata: result.metadata, timestamps: result.timestamps },
                    [result.timestamps.buffer],
                    _id
                );
                break;
            }
            case 'beginPgs': {
                disposeSession(request.sessionId);
                const parser = new wasmModule.PgsParser();
                parser.reset();
                pgsParsers.set(request.sessionId, parser);
                const timestamps = parser.getTimestamps();
                postResponse(
                    { type: 'pgsProgress', count: 0, added: 0, partial: true, metadata: buildPgsMetadata(parser), timestamps },
                    [timestamps.buffer],
                    _id
                );
                break;
            }
            case 'appendPgs': {
                let parser = pgsParsers.get(request.sessionId);
                if (!parser) {
                    parser = new wasmModule.PgsParser();
                    parser.reset();
                    pgsParsers.set(request.sessionId, parser);
                }
                const timestampBase = parser.count;
                const added = parser.feed(new Uint8Array(request.data));
                if (added > 0) clearOffscreenSurfaceCache(request.sessionId);
                const timestamps = parser.getTimestampsFrom(timestampBase);
                postResponse(
                    { type: 'pgsProgress', count: parser.count, added, partial: true, metadata: buildPgsMetadata(parser), timestamps, timestampBase },
                    [timestamps.buffer],
                    _id
                );
                break;
            }
            case 'finishPgs': {
                const parser = pgsParsers.get(request.sessionId);
                if (!parser) {
                    postResponse({ type: 'error', message: 'PGS session not found for finishPgs' }, [], _id);
                    break;
                }
                const count = parser.finishFeed();
                clearOffscreenSurfaceCache(request.sessionId);
                const timestamps = parser.getTimestamps();
                postResponse(
                    { type: 'pgsProgress', count, added: 0, partial: false, metadata: buildPgsMetadata(parser), timestamps },
                    [timestamps.buffer],
                    _id
                );
                break;
            }
            case 'resetPgs': {
                let parser = pgsParsers.get(request.sessionId);
                if (!parser) {
                    parser = new wasmModule.PgsParser();
                    pgsParsers.set(request.sessionId, parser);
                }
                parser.reset();
                clearOffscreenSurfaceCache(request.sessionId);
                const timestamps = parser.getTimestamps();
                postResponse(
                    { type: 'pgsProgress', count: 0, added: 0, partial: true, metadata: buildPgsMetadata(parser), timestamps },
                    [timestamps.buffer],
                    _id
                );
                break;
            }
            case 'loadDvb': {
                disposeSession(request.sessionId);
                const { result } = createAndRegisterParser(dvbParsers, request.sessionId, wasmModule.DvbParser, (parser) => {
                    const count = parser.parse(new Uint8Array(request.data));
                    const timestamps = parser.getTimestamps();
                    const endTimestamps = parser.getEndTimestamps();
                    const metadata = buildDvbMetadata(parser);
                    return { count, timestamps, endTimestamps, metadata };
                });
                postResponse(
                    { type: 'dvbLoaded', count: result.count, byteLength: request.data.byteLength, metadata: result.metadata, timestamps: result.timestamps, endTimestamps: result.endTimestamps },
                    [result.timestamps.buffer, result.endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'beginDvb': {
                disposeSession(request.sessionId);
                const parser = new wasmModule.DvbParser();
                parser.reset();
                dvbParsers.set(request.sessionId, parser);
                const timestamps = parser.getTimestamps();
                const endTimestamps = parser.getEndTimestamps();
                postResponse(
                    { type: 'dvbProgress', count: 0, added: 0, partial: true, metadata: buildDvbMetadata(parser), timestamps, endTimestamps },
                    [timestamps.buffer, endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'appendDvb': {
                let parser = dvbParsers.get(request.sessionId);
                if (!parser) {
                    parser = new wasmModule.DvbParser();
                    parser.reset();
                    dvbParsers.set(request.sessionId, parser);
                }
                const previousCount = parser.count;
                const added = parser.feed(new Uint8Array(request.data));
                if (added > 0) clearOffscreenSurfaceCache(request.sessionId);
                const timestampBase = added > 0 ? Math.max(0, previousCount - 1) : parser.count;
                const timestamps = parser.getTimestampsFrom(timestampBase);
                const endTimestamps = parser.getEndTimestampsFrom(timestampBase);
                postResponse(
                    { type: 'dvbProgress', count: parser.count, added, partial: true, metadata: buildDvbMetadata(parser), timestamps, endTimestamps, timestampBase },
                    [timestamps.buffer, endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'finishDvb': {
                const parser = dvbParsers.get(request.sessionId);
                if (!parser) {
                    postResponse({ type: 'error', message: 'DVB session not found for finishDvb' }, [], _id);
                    break;
                }
                const previousCount = parser.count;
                parser.finishFeed();
                clearOffscreenSurfaceCache(request.sessionId);
                const count = parser.count;
                const added = count - previousCount;
                const timestamps = parser.getTimestamps();
                const endTimestamps = parser.getEndTimestamps();
                postResponse(
                    { type: 'dvbProgress', count, added, partial: false, metadata: buildDvbMetadata(parser), timestamps, endTimestamps },
                    [timestamps.buffer, endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'resetDvb': {
                let parser = dvbParsers.get(request.sessionId);
                if (!parser) {
                    parser = new wasmModule.DvbParser();
                    dvbParsers.set(request.sessionId, parser);
                }
                parser.reset();
                clearOffscreenSurfaceCache(request.sessionId);
                const timestamps = parser.getTimestamps();
                const endTimestamps = parser.getEndTimestamps();
                postResponse(
                    { type: 'dvbProgress', count: 0, added: 0, partial: true, metadata: buildDvbMetadata(parser), timestamps, endTimestamps },
                    [timestamps.buffer, endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'loadVobSub': {
                disposeSession(request.sessionId);
                const { parser, result } = createAndRegisterParser(vobSubParsers, request.sessionId, wasmModule.VobSubParser, (p) => {
                    p.loadFromData(request.idxContent, new Uint8Array(request.subData));
                    const timestamps = p.getTimestamps();
                    const metadata = buildVobSubMetadata(p);
                    return { timestamps, metadata };
                });
                postResponse(
                    { type: 'vobSubLoaded', count: parser.count, metadata: result.metadata, timestamps: result.timestamps },
                    [result.timestamps.buffer],
                    _id
                );
                break;
            }
            case 'loadVobSubIdx': {
                disposeSession(request.sessionId);
                const { parser, result } = createAndRegisterParser(vobSubParsers, request.sessionId, wasmModule.VobSubParser, (p) => {
                    p.loadFromIdx(request.idxContent);
                    const timestamps = p.getTimestamps();
                    const filePositions = p.getCueFilePositions();
                    const metadata = buildVobSubMetadata(p);
                    return { timestamps, filePositions, metadata };
                });
                postResponse(
                    {
                        type: 'vobSubProgress',
                        count: parser.count,
                        partial: true,
                        hasSubData: !!parser.hasSubData,
                        metadata: result.metadata,
                        timestamps: result.timestamps,
                        filePositions: result.filePositions
                    },
                    [result.timestamps.buffer, result.filePositions.buffer],
                    _id
                );
                break;
            }
            case 'setVobSubTotalSize': {
                const parser = vobSubParsers.get(request.sessionId);
                if (!parser) {
                    postResponse({ type: 'error', message: 'VobSub session not found for setVobSubTotalSize' }, [], _id);
                    break;
                }
                parser.setSubTotalSize(request.totalBytes);
                postResponse({ type: 'vobSubTotalSizeSet' }, [], _id);
                break;
            }
            case 'addVobSubSubRange': {
                const parser = vobSubParsers.get(request.sessionId);
                if (!parser) {
                    postResponse({ type: 'error', message: 'VobSub session not found for addVobSubSubRange' }, [], _id);
                    break;
                }
                parser.addSubRange(request.startOffset, new Uint8Array(request.data));
                const surface = offscreenSurfaces.get(request.sessionId);
                const refinedIndices = [];
                const refinedEndTimes = [];
                if (typeof request.cueStartIndex === 'number' && typeof request.cueEndIndex === 'number') {
                    const startIdx = Math.max(0, request.cueStartIndex | 0);
                    const endIdx = Math.min(parser.count - 1, request.cueEndIndex | 0);
                    for (let i = startIdx; i <= endIdx; i++) {
                        if (surface && surface.frameCache) {
                            const key = 'vobsub:' + i;
                            const existing = surface.frameCache.get(key);
                            if (existing) {
                                surface.frameCacheBytes -= existing.bytes;
                                releaseCachedOffscreenEntry(existing);
                                surface.frameCache.delete(key);
                            }
                        }
                        if (parser.hasSubRangeForCue(i)) {
                            refinedIndices.push(i);
                            refinedEndTimes.push(parser.getCueEndTime(i));
                        }
                    }
                }
                const indicesArr = new Uint32Array(refinedIndices);
                const endsArr = new Float64Array(refinedEndTimes);
                postResponse(
                    {
                        type: 'vobSubRangeAdded',
                        sparseBytesLoaded: parser.sparseBytesLoaded,
                        refinedIndices: indicesArr,
                        refinedEndTimes: endsArr
                    },
                    [indicesArr.buffer, endsArr.buffer],
                    _id
                );
                break;
            }
            case 'attachVobSubData': {
                const parser = vobSubParsers.get(request.sessionId);
                if (!parser) {
                    postResponse({ type: 'error', message: 'VobSub session not found for attachVobSubData' }, [], _id);
                    break;
                }
                parser.attachSubData(new Uint8Array(request.subData));
                clearOffscreenSurfaceCache(request.sessionId);
                const timestamps = parser.getTimestamps();
                postResponse(
                    {
                        type: 'vobSubProgress',
                        count: parser.count,
                        partial: false,
                        hasSubData: !!parser.hasSubData,
                        metadata: buildVobSubMetadata(parser),
                        timestamps
                    },
                    [timestamps.buffer],
                    _id
                );
                break;
            }
            case 'loadVobSubMks': {
                disposeSession(request.sessionId);
                const { parser, result } = createAndRegisterParser(vobSubParsers, request.sessionId, wasmModule.VobSubParser, (p) => {
                    p.loadFromMks(new Uint8Array(request.subData));
                    const timestamps = p.getTimestamps();
                    const metadata = buildVobSubMetadata(p);
                    return { timestamps, metadata };
                });
                postResponse(
                    { type: 'vobSubLoaded', count: parser.count, metadata: result.metadata, timestamps: result.timestamps },
                    [result.timestamps.buffer],
                    _id
                );
                break;
            }
            case 'loadVobSubOnly': {
                disposeSession(request.sessionId);
                const { parser, result } = createAndRegisterParser(vobSubParsers, request.sessionId, wasmModule.VobSubParser, (p) => {
                    p.loadFromSubOnly(new Uint8Array(request.subData));
                    const timestamps = p.getTimestamps();
                    const metadata = buildVobSubMetadata(p);
                    return { timestamps, metadata };
                });
                postResponse(
                    { type: 'vobSubLoaded', count: parser.count, metadata: result.metadata, timestamps: result.timestamps },
                    [result.timestamps.buffer],
                    _id
                );
                break;
            }
            case 'setSessionEpoch': {
                const current = sessionEpochs.get(request.sessionId) || 0;
                if (request.epoch > current) {
                    sessionEpochs.set(request.sessionId, request.epoch);
                }
                postResponse({ type: 'epochSet' }, [], _id);
                break;
            }
            case 'renderPgsAtIndex': {
                if (!checkAndUpdateEpoch(request.sessionId, request.epoch)) {
                    postResponse({ type: 'pgsFrame', frame: null, skipped: true }, [], _id);
                    break;
                }
                const parser = pgsParsers.get(request.sessionId);
                if (!parser) { postResponse({ type: 'pgsFrame', frame: null }, [], _id); break; }
                const frame = parser.renderAtIndex(request.index);
                const renderIssue = parser.lastRenderIssue || '';
                if (!frame) { postResponse({ type: 'pgsFrame', frame: null, renderIssue }, [], _id); break; }
                const frameData = convertFrame(frame, false);
                postResponse({ type: 'pgsFrame', frame: frameData, renderIssue }, frameData.compositions.map((c) => c.rgba.buffer), _id);
                break;
            }
            case 'renderDvbAtIndex': {
                if (!checkAndUpdateEpoch(request.sessionId, request.epoch)) {
                    postResponse({ type: 'dvbFrame', frame: null, skipped: true }, [], _id);
                    break;
                }
                const parser = dvbParsers.get(request.sessionId);
                if (!parser) { postResponse({ type: 'dvbFrame', frame: null }, [], _id); break; }
                const frame = parser.renderAtIndex(request.index);
                const renderIssue = parser.lastRenderIssue || '';
                if (!frame) { postResponse({ type: 'dvbFrame', frame: null, renderIssue }, [], _id); break; }
                const frameData = convertFrame(frame, false);
                postResponse({ type: 'dvbFrame', frame: frameData, renderIssue }, frameData.compositions.map((c) => c.rgba.buffer), _id);
                break;
            }
            case 'renderVobSubAtIndex': {
                if (!checkAndUpdateEpoch(request.sessionId, request.epoch)) {
                    postResponse({ type: 'vobSubFrame', frame: null, skipped: true }, [], _id);
                    break;
                }
                const parser = vobSubParsers.get(request.sessionId);
                if (!parser) { postResponse({ type: 'vobSubFrame', frame: null }, [], _id); break; }
                const frame = parser.renderAtIndex(request.index);
                const renderIssue = parser.lastRenderIssue || '';
                if (!frame) { postResponse({ type: 'vobSubFrame', frame: null, renderIssue }, [], _id); break; }
                const frameData = convertFrame(frame, true);
                postResponse({ type: 'vobSubFrame', frame: frameData, renderIssue }, frameData.compositions.map((c) => c.rgba.buffer), _id);
                break;
            }
            case 'findPgsIndex': {
                const parser = pgsParsers.get(request.sessionId);
                postResponse({ type: 'pgsIndex', index: parser ? parser.findIndexAtTimestamp(request.timeMs) : -1 }, [], _id);
                break;
            }
            case 'findDvbIndex': {
                const parser = dvbParsers.get(request.sessionId);
                postResponse({ type: 'dvbIndex', index: parser ? parser.findIndexAtTimestamp(request.timeMs) : -1 }, [], _id);
                break;
            }
            case 'findVobSubIndex': {
                const parser = vobSubParsers.get(request.sessionId);
                postResponse({ type: 'vobSubIndex', index: parser ? parser.findIndexAtTimestamp(request.timeMs) : -1 }, [], _id);
                break;
            }
            case 'getPgsTimestamps': {
                const parser = pgsParsers.get(request.sessionId);
                const timestamps = parser ? parser.getTimestamps() : new Float64Array(0);
                postResponse({ type: 'pgsTimestamps', timestamps }, [timestamps.buffer], _id);
                break;
            }
            case 'getDvbTimestamps': {
                const parser = dvbParsers.get(request.sessionId);
                const timestamps = parser ? parser.getTimestamps() : new Float64Array(0);
                postResponse({ type: 'dvbTimestamps', timestamps }, [timestamps.buffer], _id);
                break;
            }
            case 'getVobSubTimestamps': {
                const parser = vobSubParsers.get(request.sessionId);
                const timestamps = parser ? parser.getTimestamps() : new Float64Array(0);
                const endTimestamps = parser
                    ? (typeof parser.getCueEndTimes === 'function'
                        ? parser.getCueEndTimes()
                        : (() => {
                            const ends = new Float64Array(timestamps.length);
                            for (let i = 0; i < timestamps.length; i++) ends[i] = parser.getCueEndTime(i);
                            return ends;
                        })())
                    : new Float64Array(0);
                postResponse(
                    { type: 'vobSubTimestamps', timestamps, endTimestamps },
                    [timestamps.buffer, endTimestamps.buffer],
                    _id
                );
                break;
            }
            case 'clearPgsCache': {
                pgsParsers.get(request.sessionId)?.clearCache();
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'cleared' }, [], _id);
                break;
            }
            case 'clearDvbCache': {
                dvbParsers.get(request.sessionId)?.clearCache();
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'cleared' }, [], _id);
                break;
            }
            case 'clearVobSubCache': {
                vobSubParsers.get(request.sessionId)?.clearCache();
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'cleared' }, [], _id);
                break;
            }
            case 'disposePgs': {
                const parser = pgsParsers.get(request.sessionId);
                if (parser) {
                    freeWasm(parser);
                    pgsParsers.delete(request.sessionId);
                }
                clearOffscreenSurfaceCache(request.sessionId);
                sessionEpochs.delete(request.sessionId);
                postResponse({ type: 'disposed' }, [], _id);
                break;
            }
            case 'disposeDvb': {
                const parser = dvbParsers.get(request.sessionId);
                if (parser) {
                    freeWasm(parser);
                    dvbParsers.delete(request.sessionId);
                }
                clearOffscreenSurfaceCache(request.sessionId);
                sessionEpochs.delete(request.sessionId);
                postResponse({ type: 'disposed' }, [], _id);
                break;
            }
            case 'disposeVobSub': {
                const parser = vobSubParsers.get(request.sessionId);
                if (parser) {
                    freeWasm(parser);
                    vobSubParsers.delete(request.sessionId);
                }
                clearOffscreenSurfaceCache(request.sessionId);
                sessionEpochs.delete(request.sessionId);
                postResponse({ type: 'disposed' }, [], _id);
                break;
            }
            case 'setVobSubDebandEnabled': {
                vobSubParsers.get(request.sessionId)?.setDebandEnabled(request.enabled);
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'debandSet' }, [], _id);
                break;
            }
            case 'setVobSubDebandThreshold': {
                vobSubParsers.get(request.sessionId)?.setDebandThreshold(request.threshold);
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'debandSet' }, [], _id);
                break;
            }
            case 'setVobSubDebandRange': {
                vobSubParsers.get(request.sessionId)?.setDebandRange(request.range);
                clearOffscreenSurfaceCache(request.sessionId);
                postResponse({ type: 'debandSet' }, [], _id);
                break;
            }
            case 'attachOffscreenCanvas': {
                const canvas = request.canvas;
                if (!canvas || typeof canvas.getContext !== 'function') {
                    throw new Error('OffscreenCanvas attach requires a transferable OffscreenCanvas');
                }
                if (offscreenSurfaces.has(request.sessionId)) {
                    throw new Error('OffscreenCanvas already attached for this session');
                }
                const ctx = canvas.getContext('2d', { alpha: true, desynchronized: true });
                if (!ctx) {
                    throw new Error('OffscreenCanvas 2D context unavailable');
                }
                const buffer = new OffscreenCanvas(1, 1);
                const bufferCtx = buffer.getContext('2d', { alpha: true, desynchronized: true });
                if (!bufferCtx) {
                    throw new Error('OffscreenCanvas buffer 2D context unavailable');
                }
                offscreenSurfaces.set(request.sessionId, {
                    canvas,
                    ctx,
                    buffer,
                    bufferCtx,
                    frameCache: new Map(),
                    frameCacheBytes: 0,
                    lastDirtyRect: null,
                    needsFullClear: true,
                    lastSettings: null
                });
                postResponse({ type: 'offscreenAttached' }, [], _id);
                break;
            }
            case 'resizeOffscreenCanvas': {
                const surface = offscreenSurfaces.get(request.sessionId);
                if (surface) {
                    const width = Math.max(1, request.width | 0);
                    const height = Math.max(1, request.height | 0);
                    if (surface.canvas.width !== width || surface.canvas.height !== height) {
                        surface.canvas.width = width;
                        surface.canvas.height = height;
                        surface.lastDirtyRect = null;
                        surface.needsFullClear = true;
                    }
                }
                postResponse({ type: 'offscreenResized' }, [], _id);
                break;
            }
            case 'detachOffscreenCanvas': {
                detachOffscreenSurface(request.sessionId);
                postResponse({ type: 'offscreenDetached' }, [], _id);
                break;
            }
            case 'clearOffscreenCanvas': {
                const surface = offscreenSurfaces.get(request.sessionId);
                if (surface) {
                    surface.ctx.clearRect(0, 0, surface.canvas.width, surface.canvas.height);
                    surface.lastDirtyRect = null;
                    surface.needsFullClear = false;
                }
                postResponse({ type: 'offscreenCleared' }, [], _id);
                break;
            }
            case 'presentOffscreen': {
                if (!checkAndUpdateEpoch(request.sessionId, request.epoch)) {
                    postResponse({ type: 'offscreenPresented', status: 'empty', skipped: true, compositionCount: 0 }, [], _id);
                    break;
                }
                const surface = offscreenSurfaces.get(request.sessionId);
                if (!surface) {
                    postResponse({ type: 'offscreenPresented', status: 'failed', fatal: true, renderIssue: 'OFFSCREEN_SURFACE_MISSING' }, [], _id);
                    break;
                }

                const canvasWidth = Math.max(1, request.canvasWidth | 0);
                const canvasHeight = Math.max(1, request.canvasHeight | 0);
                const settings = request.displaySettings || {
                    scale: 1, aspectMode: 'stretch', verticalOffset: 0, horizontalOffset: 0,
                    horizontalAlign: 'center', bottomPadding: 0, safeArea: 0, opacity: 1
                };

                if (request.index < 0) {
                    if (surface.canvas.width !== canvasWidth || surface.canvas.height !== canvasHeight) {
                        surface.canvas.width = canvasWidth;
                        surface.canvas.height = canvasHeight;
                        surface.needsFullClear = true;
                        surface.lastDirtyRect = null;
                    }
                    clearOffscreenSurface(surface);
                    postResponse({ type: 'offscreenPresented', status: 'cleared', compositionCount: 0 }, [], _id);
                    break;
                }

                const cacheKey = request.format + ':' + request.index;
                const cachedEntry = getOffscreenCachedFrame(surface, cacheKey);
                if (cachedEntry !== undefined) {
                    const presented = presentCachedEntryToOffscreen(
                        surface,
                        cachedEntry,
                        canvasWidth,
                        canvasHeight,
                        settings
                    );
                    postResponse({
                        type: 'offscreenPresented',
                        status: presented.status,
                        renderIssue: '',
                        width: presented.width,
                        height: presented.height,
                        compositionCount: presented.compositionCount,
                        bounds: presented.bounds || null
                    }, [], _id);
                    break;
                }

                let rendered = null;
                let renderIssue = '';
                const isVobSub = request.format === 'vobsub';
                if (request.format === 'pgs') {
                    const parser = pgsParsers.get(request.sessionId);
                    if (!parser) {
                        postResponse({ type: 'offscreenPresented', status: 'failed', fatal: true, renderIssue: 'PARSER_MISSING' }, [], _id);
                        break;
                    }
                    rendered = parser.renderAtIndex(request.index);
                    renderIssue = parser.lastRenderIssue || '';
                } else if (request.format === 'dvb') {
                    const parser = dvbParsers.get(request.sessionId);
                    if (!parser) {
                        postResponse({ type: 'offscreenPresented', status: 'failed', fatal: true, renderIssue: 'PARSER_MISSING' }, [], _id);
                        break;
                    }
                    rendered = parser.renderAtIndex(request.index);
                    renderIssue = parser.lastRenderIssue || '';
                } else {
                    const parser = vobSubParsers.get(request.sessionId);
                    if (!parser) {
                        postResponse({ type: 'offscreenPresented', status: 'failed', fatal: true, renderIssue: 'PARSER_MISSING' }, [], _id);
                        break;
                    }
                    rendered = parser.renderAtIndex(request.index);
                    renderIssue = parser.lastRenderIssue || '';
                }

                if (!rendered) {
                    if (surface.canvas.width !== canvasWidth || surface.canvas.height !== canvasHeight) {
                        surface.canvas.width = canvasWidth;
                        surface.canvas.height = canvasHeight;
                        surface.needsFullClear = true;
                        surface.lastDirtyRect = null;
                    }
                    clearOffscreenSurface(surface);
                    postResponse({
                        type: 'offscreenPresented',
                        status: renderIssue ? 'failed' : 'empty',
                        renderIssue,
                        compositionCount: 0
                    }, [], _id);
                    break;
                }

                const presented = presentWasmFrameToOffscreen(
                    surface,
                    cacheKey,
                    rendered,
                    isVobSub,
                    renderIssue,
                    canvasWidth,
                    canvasHeight,
                    settings
                );
                postResponse({
                    type: 'offscreenPresented',
                    status: presented.status,
                    renderIssue,
                    width: presented.width,
                    height: presented.height,
                    compositionCount: presented.compositionCount,
                    bounds: presented.bounds || null
                }, [], _id);
                break;
            }
        }
    } catch (error) {
        postResponse({ type: 'error', message: error instanceof Error ? error.message : String(error) }, [], _id);
    }
};`
}

/** Whether the shared worker has finished WASM initialization. */
export function isWorkerReady(): boolean {
  return sharedWorker !== null
}

export function getOrCreateWorker(): Promise<Worker> {
  if (sharedWorker) return Promise.resolve(sharedWorker)
  if (workerInitPromise) return workerInitPromise

  const initPromise = initializeWorker()
  workerInitPromise = initPromise
  void initPromise.then(
    () => {
      if (workerInitPromise === initPromise) workerInitPromise = null
    },
    () => {
      if (workerInitPromise === initPromise) workerInitPromise = null
    }
  )

  return initPromise
}

/** Pre-initialize the shared subtitle worker. */
export function warmup(): Promise<void> {
  return ready()
}

/** Wait until the shared worker is ready for parse/render requests. */
export async function ready(): Promise<void> {
  if (!isWorkerAvailable()) return
  if (sharedWorker) return
  await getOrCreateWorker()
}

async function initializeWorker(): Promise<Worker> {
  const blob = new Blob([createWorkerScript()], { type: 'application/javascript' })
  const workerUrl = URL.createObjectURL(blob)
  let worker: Worker
  try {
    worker = new Worker(workerUrl, { type: 'module' })
  } catch (error) {
    URL.revokeObjectURL(workerUrl)
    throw error instanceof Error ? error : new Error(String(error))
  }

  worker.onmessage = (event: MessageEvent<WorkerResponse & { _id?: number }>) => {
    const { _id, ...response } = event.data
    if (_id === undefined) return

    const callback = pendingCallbacks.get(_id)
    if (!callback) return

    pendingCallbacks.delete(_id)
    if (response.type === 'error' && callback.requestType === 'init') {
      callback.reject(new Error(response.message))
    } else {
      callback.resolve(response as WorkerResponse)
    }
  }

  worker.onerror = (event) => {
    const error = event instanceof ErrorEvent ? new Error(event.message) : new Error(String(event))
    rejectWorkerCallbacks(worker, error)
    if (sharedWorker === worker) sharedWorker = null
    try {
      worker.terminate()
    } catch {}
  }

  try {
    const initResponse = await sendToWorkerInstance(worker, {
      type: 'init',
      wasmUrl: getWasmUrl(),
      glueUrl: getWasmGlueUrl()
    })
    if (initResponse.type === 'error') {
      throw new Error(initResponse.message)
    }
    if (initResponse.type !== 'initComplete' || !initResponse.success) {
      throw new Error('Worker WASM initialization failed')
    }
    sharedWorker = worker
    return worker
  } catch (error) {
    const workerError = error instanceof Error ? error : new Error(String(error))
    rejectWorkerCallbacks(worker, workerError)
    if (sharedWorker === worker) sharedWorker = null
    try {
      worker.terminate()
    } catch {}
    throw workerError
  } finally {
    URL.revokeObjectURL(workerUrl)
  }
}

const WORKER_TIMEOUT = 30000

export function sendToWorker(request: WorkerRequest, timeout = WORKER_TIMEOUT): Promise<WorkerResponse> {
  if (!sharedWorker) {
    return Promise.reject(new Error('Worker not initialized'))
  }

  return sendToWorkerInstance(sharedWorker, request, timeout)
}

function sendToWorkerInstance(
  worker: Worker,
  request: WorkerRequest,
  timeout = WORKER_TIMEOUT
): Promise<WorkerResponse> {
  return new Promise((resolve, reject) => {
    const id = ++messageId
    const timeoutId = setTimeout(() => {
      pendingCallbacks.delete(id)
      reject(new Error(`Worker operation timed out after ${timeout}ms`))
    }, timeout)

    pendingCallbacks.set(id, {
      worker,
      requestType: request.type,
      resolve: (response) => {
        clearTimeout(timeoutId)
        resolve(response)
      },
      reject: (error) => {
        clearTimeout(timeoutId)
        reject(error)
      }
    })

    const transfers: Transferable[] = []
    if ('data' in request && request.data instanceof ArrayBuffer) transfers.push(request.data)
    if ('subData' in request && request.subData instanceof ArrayBuffer) transfers.push(request.subData)
    if ('canvas' in request && request.canvas) transfers.push(request.canvas)

    try {
      worker.postMessage({ ...request, _id: id }, transfers)
    } catch (error) {
      pendingCallbacks.delete(id)
      clearTimeout(timeoutId)
      reject(error instanceof Error ? error : new Error(String(error)))
    }
  })
}

function rejectWorkerCallbacks(worker: Worker, error: Error): void {
  for (const [id, callback] of pendingCallbacks) {
    if (callback.worker !== worker) continue
    pendingCallbacks.delete(id)
    callback.reject(error)
  }
}

export function resetWorkerForTests(): void {
  if (sharedWorker) {
    try {
      sharedWorker.terminate()
    } catch {}
  }
  sharedWorker = null
  workerInitPromise = null
  for (const [, callback] of pendingCallbacks) {
    callback.reject(new Error('Worker reset for tests'))
  }
  pendingCallbacks.clear()
}
