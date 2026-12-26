# libbitsub API Reference

## Top-level exports

| Export                                  | Signature                                                                                                                                                              | Notes                                                                                                                                                                  |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initWasm`                              | `() => Promise<void>`                                                                                                                                                  | Must be called before any parser or renderer. Safe to call multiple times.                                                                                             |
| `isWasmInitialized`                     | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `warmup`                                | `() => Promise<void>`                                                                                                                                                  | Pre-initialize the shared subtitle worker (and its WASM). Safe to call multiple times; concurrent callers share one init promise. No-ops when Workers are unavailable. |
| `ready`                                 | `() => Promise<void>`                                                                                                                                                  | Resolves when the shared worker is ready for parse/render requests. Starts init if needed (same as `warmup`).                                                          |
| `isWorkerAvailable`                     | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `isWorkerReady`                         | `() => boolean`                                                                                                                                                        | `true` only after worker WASM initialization succeeds.                                                                                                                 |
| `isWebGPUSupported`                     | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `getRuntimeCapabilities`                | `() => RuntimeCapabilities`                                                                                                                                            | Snapshot of worker / OffscreenCanvas / GPU / Canvas2D support plus `preferredPresentPath` and human-readable `reasons` for fallback UI copy                            |
| `canUseWorkerOffscreenRender`           | `() => boolean`                                                                                                                                                        | `true` when Worker + OffscreenCanvas + `transferControlToOffscreen` + Canvas2D are all available                                                                       |
| `isOffscreenCanvasSupported`            | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `isOffscreenCanvas2DSupported`          | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `isTransferControlToOffscreenSupported` | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `isCanvas2DSupported`                   | `() => boolean`                                                                                                                                                        |                                                                                                                                                                        |
| `detectSubtitleFormat`                  | `(source: AutoSubtitleSource) => 'pgs' \| 'vobsub' \| 'dvb' \| null`                                                                                                   | Uses file hints and binary magic bytes; DVB before VobSub PES; `.idx` still forces VobSub; includes `.mks` `S_VOBSUB`                                                  |
| `createAutoSubtitleRenderer`            | `(options: AutoVideoSubtitleOptions) => PgsRenderer \| VobSubRenderer \| DvbRenderer`                                                                                  | Throws if format cannot be determined                                                                                                                                  |
| `openSubtitles`                         | `(source: AutoSubtitleSource, options?: SubtitleDiagnosticsOptions) => Promise<OpenedSubtitles>`                                                                       | Initializes WASM, auto-detects the format, and returns a normalized low-level handle                                                                                   |
| `probeRangeSupport`                     | `(url: string, options?: AssetFetchOptions) => Promise<RangeProbeResult>`                                                                                              | Probe HTTP Range support and content length                                                                                                                            |
| `fetchSubtitleAsset`                    | `(url: string, options?: AssetFetchOptions, onChunk?) => Promise<{ data, strategy, rangeSupported, total }>`                                                           | Range/stream-aware binary download with progressive chunk callbacks                                                                                                    |
| `fetchSubtitleText`                     | `(url: string, options?: AssetFetchOptions) => Promise<string>`                                                                                                        | Text download helper for small assets such as `.idx`                                                                                                                   |
| `renderFrameData`                       | `(frame: SubtitleData, options?: SubtitleFrameRenderOptions) => SubtitleRenderedFrameData \| null`                                                                     | Composes subtitle compositions into a single `ImageData` export                                                                                                        |
| `toCanvas`                              | `(frame: SubtitleData \| SubtitleRenderedFrameData, target?: SubtitleFrameCanvasTarget, options?: SubtitleFrameCanvasOptions) => HTMLCanvasElement \| OffscreenCanvas` | Draws a frame export to a new or existing canvas or 2D context                                                                                                         |
| `toImageBitmap`                         | `(frame: SubtitleData \| SubtitleRenderedFrameData, options?: SubtitleFrameRenderOptions) => Promise<ImageBitmap>`                                                     | Creates an `ImageBitmap` from a composed subtitle frame                                                                                                                |
| `toBlob`                                | `(frame: SubtitleData \| SubtitleRenderedFrameData, type?: string, quality?: number, options?: SubtitleFrameRenderOptions) => Promise<Blob>`                           | Encodes a composed subtitle frame, defaulting to PNG                                                                                                                   |
| `SubtitleDiagnosticError`               | `class extends Error`                                                                                                                                                  | Structured diagnostic error with `code`, `format`, and `details`                                                                                                       |
| `createSubtitleDiagnosticError`         | `(code, message, options?) => SubtitleDiagnosticError`                                                                                                                 | Create a typed diagnostics error manually                                                                                                                              |
| `normalizeSubtitleError`                | `(error, context?) => SubtitleDiagnosticError`                                                                                                                         | Map generic errors into stable libbitsub diagnostic codes                                                                                                              |

Legacy aliases: `PGSRenderer`, `VobsubRenderer`, `UnifiedSubtitleRenderer`.

---

## Optional player integrations

Subpath exports keep player/React packages out of the core dependency graph. Peers are optional and only required when importing that entry.

| Subpath                  | Main export                                                | Peer dependency                |
| ------------------------ | ---------------------------------------------------------- | ------------------------------ |
| `libbitsub/integrations` | `attachBitSub`, `createBitSubRenderer`, `BitSubController` | —                              |
| `libbitsub/videojs`      | `registerBitSubPlugin(videojs, pluginName?)`               | `video.js` >= 7 (optional)     |
| `libbitsub/shaka`        | `attachBitSubToShaka(player, options?)`                    | `shaka-player` >= 4 (optional) |
| `libbitsub/hlsjs`        | `attachBitSubToHls(hls, options?)`                         | `hls.js` >= 1 (optional)       |
| `libbitsub/react`        | `useBitSub`, `BitSubOverlay`                               | `react` >= 18 (optional)       |

### `attachBitSub(video, options?) => BitSubController`

Shared controller used by the player adapters:

```ts
interface BitSubController {
  readonly renderer: PgsRenderer | VobSubRenderer | DvbRenderer | null
  readonly video: HTMLVideoElement | null
  readonly disposed: boolean
  load(source: BitSubSourceOptions): PgsRenderer | VobSubRenderer | DvbRenderer
  clear(): void
  dispose(): void
  getDisplaySettings(): SubtitleDisplaySettings | null
  setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void
  resetDisplaySettings(): void
  getStats(): SubtitleRendererStats | null
  setVideo(video: HTMLVideoElement | null): void
}

type BitSubSourceOptions = Omit<AutoVideoSubtitleOptions, 'video'>

interface AttachBitSubOptions extends BitSubSourceOptions {
  autoLoad?: boolean // default true
}
```

### Video.js

```ts
import { registerBitSubPlugin } from 'libbitsub/videojs'
registerBitSubPlugin(videojs)
const api = player.bitsub({ subUrl: '/movie.sup' })
api.load({ subUrl: '/other.sup' })
api.clear()
api.controller() // BitSubController | null
```

### Shaka Player / hls.js

```ts
import { attachBitSubToShaka } from 'libbitsub/shaka'
import { attachBitSubToHls } from 'libbitsub/hlsjs'

const shakaBitsub = attachBitSubToShaka(player, { subUrl: '/movie.sup' })
const hlsBitsub = attachBitSubToHls(hls, { subUrl: '/movie.sup' })
```

Both handles extend `BitSubController` and add `player` / `hls` references. Call `dispose()` when tearing down.

### React

```ts
import { useBitSub, BitSubOverlay } from 'libbitsub/react'

const { controller, error } = useBitSub(videoRef, { subUrl, enabled: true })
// or
<BitSubOverlay videoRef={videoRef} subUrl={subUrl} displaySettings={{ scale: 1.1 }} />
```

Use either the hook or the overlay component for a given video element, not both. See `examples/` for full recipes.

---

## `VideoSubtitleOptions`

Accepted by `PgsRenderer` constructor:

```ts
interface VideoSubtitleOptions {
  video: HTMLVideoElement
  subUrl?: string // URL to subtitle file
  subContent?: ArrayBuffer // in-memory subtitle data (alternative to subUrl)
  onLoading?: () => void
  onLoaded?: () => void
  onError?: (error: Error) => void // libbitsub emits SubtitleDiagnosticError instances here
  onWebGPUFallback?: () => void
  onWebGL2Fallback?: () => void
  /** Prefer Worker OffscreenCanvas present on the Canvas2D tier (default true). */
  offscreenRender?: boolean
  frameAwareSync?: boolean // default true; uses requestVideoFrameCallback when available
  displaySettings?: Partial<SubtitleDisplaySettings>
  cacheLimit?: number // default 24
  prefetchWindow?: { before?: number; after?: number }
  streamingLoad?: boolean // default true — progressive URL loads
  rangeRequests?: boolean // default true — HTTP Range when supported
  maxSubtitleBytes?: number // default 256 MiB — larger downloads are rejected
  onEvent?: (event: SubtitleRendererEvent) => void
  debug?: boolean
  onWarning?: (warning: SubtitleDiagnosticWarning) => void
  timeOffset?: number
}
```

Low-level parsers accept the same diagnostics subset via:

```ts
interface SubtitleDiagnosticsOptions {
  debug?: boolean
  onWarning?: (warning: SubtitleDiagnosticWarning) => void
}
```

`VideoVobSubOptions` extends `VideoSubtitleOptions` with:

- `idxUrl?: string` — URL to the .idx file (defaults to `subUrl` with `.idx` extension)
- `idxContent?: string` — in-memory .idx content
- `fileName?: string` — file name hint used to classify `.mks` inputs as embedded VobSub sources

`AutoVideoSubtitleOptions` extends `VideoVobSubOptions` with:

- `fileName?: string` — file name hint for format detection

---

## `RuntimeCapabilities`

Returned by `getRuntimeCapabilities()`:

```ts
type SubtitlePresentPath = 'main-webgpu' | 'main-webgl2' | 'worker-offscreen' | 'main-canvas2d' | 'main-thread'

interface RuntimeCapabilities {
  worker: boolean
  offscreenCanvas: boolean
  transferControlToOffscreen: boolean
  offscreenCanvas2d: boolean
  workerOffscreenRender: boolean
  webgpu: boolean
  webgl2: boolean
  canvas2d: boolean
  createImageBitmap: boolean
  preferredPresentPath: SubtitlePresentPath
  reasons: string[]
}
```

Use `preferredPresentPath` and `reasons` to explain why a client is on the transfer or Canvas2D fallback path.

---

## `SubtitleDisplaySettings`

```ts
interface SubtitleDisplaySettings {
  scale: number // 0.1–3.0, default 1.0
  aspectMode: 'stretch' | 'contain' | 'cover' // default 'stretch'
  verticalOffset: number // -50 to 50, % of video height; negative = up
  horizontalOffset: number // -50 to 50, % of video width
  horizontalAlign: 'left' | 'center' | 'right' // default 'center'
  bottomPadding: number // 0–50, % of video height
  safeArea: number // 0–25, % of video dimension
  opacity: number // 0.0–1.0, default 1.0
}
```

`aspectMode` controls how the subtitle track's presentation grid is projected into the visible video box:

- `stretch`: independent X/Y scaling, default behavior.
- `contain`: uniform scaling that keeps subtitle bitmap pixels undistorted inside the box.
- `cover`: uniform scaling that fills the box while preserving subtitle shape. Use this when subtitles were authored for a taller frame than the encoded video, for example `1920x1080` PGS bitmaps over `3840x1600` cropped-scope video.

---

## Frame export helpers

```ts
type SubtitleFrameCropMode = 'bounds' | 'screen'

interface SubtitleFrameRenderOptions {
  crop?: SubtitleFrameCropMode
  maxPixels?: number // default 16,777,216 — larger outputs throw a RangeError
}

interface SubtitleRenderedFrameData {
  imageData: ImageData
  bounds: SubtitleCueBounds | null
  offsetX: number
  offsetY: number
  screenWidth: number
  screenHeight: number
  crop: SubtitleFrameCropMode
  compositionCount: number
}

type SubtitleFrameCanvasTarget =
  | HTMLCanvasElement
  | OffscreenCanvas
  | CanvasRenderingContext2D
  | OffscreenCanvasRenderingContext2D

interface SubtitleFrameCanvasOptions extends SubtitleFrameRenderOptions {
  resizeCanvas?: boolean
  clearCanvas?: boolean
}
```

Notes:

- `crop: 'bounds'` is the default. It returns a tightly cropped `ImageData` plus `offsetX` and `offsetY` for re-placement into the original subtitle presentation area.
- `crop: 'screen'` preserves the full subtitle presentation width and height.
- `renderFrameData()` returns `null` when `crop: 'bounds'` is requested for an empty frame with no visible subtitle pixels.
- `toCanvas()` creates a new canvas when `target` is omitted. Existing canvas targets resize by default; existing 2D contexts draw in place by default.

---

## `openSubtitles()`

```ts
const subtitles = await openSubtitles(source, options)
```

`openSubtitles()` is a one-shot low-level helper built on top of `UnifiedSubtitleParser.loadAuto()`. It calls `initWasm()` for you, loads the in-memory subtitle source, and returns a normalized handle with format-agnostic render and inspection methods.

```ts
interface OpenedSubtitles {
  readonly format: SubtitleFormatName
  readonly metadata: SubtitleParserMetadata
  readonly timestamps: Float64Array
  renderAtIndex(index: number): SubtitleData | undefined
  renderAtTimestamp(timeSeconds: number): SubtitleData | undefined
  renderFrameDataAtIndex(index: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
  renderFrameDataAtTimestamp(
    timeSeconds: number,
    options?: SubtitleFrameRenderOptions
  ): SubtitleRenderedFrameData | undefined
  getCueMetadata(index: number): SubtitleCueMetadata | null
  getLastRenderIssue(): string | null
  clearCache(): void
  dispose(): void
}
```

Notes:

- `format`, `metadata`, and `timestamps` are snapshots taken when the subtitle source is opened.
- This is still the low-level in-memory parser path. Provide binary data via `data` or `subData`; `fileName`, `subUrl`, `idxContent`, and `idxUrl` act as format hints or companion metadata.

---

## High-level renderers

`PgsRenderer`, `VobSubRenderer`, and `DvbRenderer` share the layout, cache, metadata, statistics, and lifecycle surface below.

### Lifecycle

| Method            | Description                               |
| ----------------- | ----------------------------------------- |
| `dispose(): void` | Release DOM, worker, and parser resources |

### PGS/DVB live push input

Omit `subUrl` and `subContent` when constructing `PgsRenderer` or `DvbRenderer` to create an empty live session. Push operations are serialized and may be called immediately after construction.

| Method                                                     | Description                                                         |
| ---------------------------------------------------------- | ------------------------------------------------------------------- |
| `append(data: Uint8Array \| ArrayBuffer): Promise<number>` | Push bytes; resolves with newly indexed cues                        |
| `flush(): Promise<number>`                                 | Drop incomplete trailing input; resolves with total indexed cues    |
| `reset(): Promise<void>`                                   | Clear parser, index, frame cache, and displayed cue; remains usable |

`flush()` does not close the renderer; additional chunks can be appended. `reset()` preserves canvas/worker setup and display configuration. VobSub does not implement this surface.

### Layout

| Method                                                                 | Description                                |
| ---------------------------------------------------------------------- | ------------------------------------------ |
| `setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void` | Merge and apply settings; forces re-render |
| `getDisplaySettings(): SubtitleDisplaySettings`                        | Returns current settings copy              |
| `resetDisplaySettings(): void`                                         | Resets to defaults; forces re-render       |

### Cache and prefetch

| Method                                                                             | Description                                  |
| ---------------------------------------------------------------------------------- | -------------------------------------------- |
| `setCacheLimit(limit: number): void`                                               | Set max cached decoded frames                |
| `getCacheLimit(): number`                                                          |                                              |
| `clearFrameCache(): void`                                                          | Clears renderer and parser-side frame cache  |
| `prefetchRange(startIndex: number, endIndex: number): Promise<void>`               | Decode and cache cues by index range         |
| `prefetchAroundTime(time: number, before?: number, after?: number): Promise<void>` | Decode cues around a playback time (seconds) |

### Metadata and stats

| Method                                                         | Description                                                     |
| -------------------------------------------------------------- | --------------------------------------------------------------- |
| `getMetadata(): SubtitleParserMetadata \| null`                | Track-level: format, cueCount, screenWidth/Height               |
| `getCurrentCueMetadata(): SubtitleCueMetadata \| null`         | Most recently displayed cue                                     |
| `getCueMetadata(index: number): SubtitleCueMetadata \| null`   | Cue by index                                                    |
| `getStats(): SubtitleRendererStats`                            | Performance statistics                                          |
| `getSynchronizationMode(): 'video-frame' \| 'animation-frame'` | Active presented-frame or compatibility clock                   |
| `getCacheStats(): SubtitleCacheStats`                          | Cache occupancy, worker readiness, and session diagnostics      |
| `getLastRenderInfo(): SubtitleLastRenderInfo \| null`          | Last render attempt snapshot, populated when `debug` is enabled |

### VobSubRenderer extras

| Method                                     | Description              |
| ------------------------------------------ | ------------------------ |
| `setDebandEnabled(enabled: boolean): void` | Enable/disable debanding |
| `setDebandThreshold(value: number): void`  | Debanding threshold      |
| `setDebandRange(value: number): void`      | Debanding range          |

`VobSubRenderer` also accepts `.mks` input through `subUrl` or `subContent` when `fileName` or binary inspection identifies an embedded `S_VOBSUB` track. In that case `idxUrl` and `idxContent` are ignored because track metadata is synthesized from the Matroska container.

---

## `PgsParser` (low-level)

```ts
const parser = new PgsParser({ debug: true, onWarning: (warning) => console.warn(warning.code) })
parser.load(data: Uint8Array): number          // full-buffer path; returns cue count
parser.reset(): void
parser.feed(chunk: Uint8Array): number         // progressive indexing; returns newly added cues
parser.finishFeed(): number
parser.pendingLen: number
parser.getTimestamps(): Float64Array           // timestamps in ms
parser.get count: number                       // display set count
parser.findIndexAtTimestamp(seconds: number): number
parser.renderAtIndex(index: number): SubtitleData | undefined
parser.renderFrameDataAtIndex(index: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.renderFrameDataAtTimestamp(seconds: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.getMetadata(): SubtitleParserMetadata
parser.getCueMetadata(index: number): SubtitleCueMetadata | null
parser.getLastRenderIssue(): string | null
```

---

## `DvbParser` (low-level)

```ts
const parser = new DvbParser({ debug: true, onWarning: (warning) => console.warn(warning.code) })
parser.load(data: Uint8Array): number          // full-buffer path; returns cue count
parser.reset(): void
parser.feed(chunk: Uint8Array): number         // progressive indexing; returns newly added cues
parser.finishFeed(): number
parser.pendingLen: number
parser.getTimestamps(): Float64Array           // cue starts in ms
parser.getEndTimestamps(): Float64Array        // page-timeout-aware cue ends in ms
parser.get count: number
parser.findIndexAtTimestamp(seconds: number): number
parser.renderAtIndex(index: number): SubtitleData | undefined
parser.renderAtTimestamp(seconds: number): SubtitleData | undefined
parser.getMetadata(): SubtitleParserMetadata
parser.getCueMetadata(index: number): SubtitleCueMetadata | null
parser.getLastRenderIssue(): string | null
```

The parser accepts libbitsub `"DV"` framing and concatenated MPEG private-stream PES packets with PTS. It renders DVB bitmap object coding method 0; character-string and reserved coding methods are ignored.

---

## `VobSubParserLowLevel` (low-level)

```ts
const parser = new VobSubParserLowLevel({ debug: true, onWarning: (warning) => console.warn(warning.code) })
parser.loadFromData(idxContent: string, subData: Uint8Array): void  // full-buffer path
parser.loadFromIdx(idxContent: string): void                        // index timestamps before .sub arrives
parser.attachSubData(subData: Uint8Array): void
parser.hasSubData: boolean
parser.loadFromMks(mksData: Uint8Array): void
parser.setDebandEnabled(enabled: boolean): void
parser.setDebandThreshold(value: number): void
parser.setDebandRange(value: number): void
parser.renderAtTimestamp(seconds: number): SubtitleData | undefined
parser.renderFrameDataAtIndex(index: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.renderFrameDataAtTimestamp(seconds: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.getCueMetadata(index: number): SubtitleCueMetadata | null
parser.getMetadata(): SubtitleParserMetadata
parser.getLastRenderIssue(): string | null
```

`loadFromMks()` extracts the first embedded `S_VOBSUB` track from a Matroska `.mks` payload, synthesizes equivalent IDX/SUB metadata in memory, and then exposes the same rendering surface as `loadFromData()`.

---

## `UnifiedSubtitleParser` (low-level)

```ts
const parser = new UnifiedSubtitleParser({ debug: true, onWarning: (warning) => console.warn(warning.code) })
parser.loadAuto(source: AutoSubtitleSource): SubtitleFormatName
// source: { data?, subData?, idxContent?, fileName?, subUrl?, idxUrl? }
parser.loadVobSubMks(mksData: Uint8Array): void
parser.renderFrameDataAtIndex(index: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.renderFrameDataAtTimestamp(seconds: number, options?: SubtitleFrameRenderOptions): SubtitleRenderedFrameData | undefined
parser.getMetadata(): SubtitleParserMetadata
parser.getCueMetadata(index: number): SubtitleCueMetadata | null
parser.getLastRenderIssue(): string | null
```

`loadAuto()` treats `.mks` input as VobSub only for embedded `S_VOBSUB` tracks. `loadVobSubMks()` is the explicit low-level entry point for that path.

Malformed `.mks` payloads are rejected before decode. The extractor validates Matroska structure, bounds decompression, and checks embedded VobSub packet headers for corrupt sizes and control offsets.

---

## Event types (`SubtitleRendererEvent`)

```ts
type AssetFetchStrategy = 'memory' | 'stream' | 'range-chunks' | 'basic'

type SubtitleRendererEvent =
  | { type: 'loading'; format: SubtitleFormatName }
  | {
      type: 'load-progress'
      format: SubtitleFormatName
      loadedBytes: number
      totalBytes: number | null
      ratio: number | null
      strategy: AssetFetchStrategy
      rangeSupported: boolean
      indexedCues: number
    }
  | { type: 'indexed'; format: SubtitleFormatName; metadata: SubtitleParserMetadata; partial: boolean }
  | { type: 'loaded'; format: SubtitleFormatName; metadata: SubtitleParserMetadata }
  | { type: 'error'; format: SubtitleFormatName; error: SubtitleDiagnosticErrorLike }
  | { type: 'warning'; warning: SubtitleDiagnosticWarning }
  | { type: 'renderer-change'; renderer: 'webgpu' | 'webgl2' | 'worker-offscreen' | 'canvas2d' }
  | { type: 'worker-state'; enabled: boolean; ready: boolean; sessionId: string | null; fallback?: boolean }
  | { type: 'cache-change'; cachedFrames: number; pendingRenders: number; cacheLimit: number }
  | { type: 'cue-change'; cue: SubtitleCueMetadata | null }
  | { type: 'stats'; stats: SubtitleRendererStatsSnapshot }
```

### Diagnostics codes

```ts
type SubtitleDiagnosticErrorCode =
  | 'UNSUPPORTED_FORMAT'
  | 'BAD_IDX'
  | 'MISSING_PALETTE'
  | 'TRACK_NOT_FOUND'
  | 'MISSING_INPUT'
  | 'FETCH_FAILED'
  | 'INVALID_SUBTITLE_DATA'
  | 'WORKER_FALLBACK'
  | 'UNKNOWN'

type SubtitleDiagnosticWarningCode =
  | 'BAD_IDX'
  | 'INVALID_FRAME_DATA'
  | 'INVALID_SUBTITLE_DATA'
  | 'MISSING_PALETTE'
  | 'RANGE_FALLBACK'
  | 'WORKER_FALLBACK'
```

`SubtitleDiagnosticErrorLike` extends `Error` with `code`, `format?`, `details?`, and `cause?`.

`SubtitleDiagnosticWarning` includes:

```ts
interface SubtitleDiagnosticWarning {
  code: SubtitleDiagnosticWarningCode
  message: string
  format?: SubtitleFormatName
  cueIndex?: number
  details?: Record<string, string | number | boolean | null | undefined>
}
```

### Cache and render diagnostics

```ts
interface SubtitleCacheStats {
  cacheLimit: number
  cachedFrames: number
  pendingRenders: number
  totalEntries: number
  usingWorker: boolean
  workerReady: boolean
  sessionId: string | null
}

interface SubtitleLastRenderInfo {
  time: number
  index: number
  status: 'rendered' | 'cleared' | 'pending' | 'empty' | 'failed'
  backend: 'webgpu' | 'webgl2' | 'worker-offscreen' | 'canvas2d' | null
  usingWorker: boolean
  cacheHit: boolean
  renderDuration: number
  frameWidth: number | null
  frameHeight: number | null
  compositionCount: number
  cue: SubtitleCueMetadata | null
  cache: SubtitleCacheStats
  capturedAt: number
}
```

---

## `SubtitleCueMetadata`

```ts
interface SubtitleCueMetadata {
  index: number
  format: 'pgs' | 'vobsub' | 'dvb'
  startTime: number // ms
  endTime: number // ms
  duration: number // ms
  screenWidth: number
  screenHeight: number
  bounds: { x: number; y: number; width: number; height: number } | null
  compositionCount: number
  paletteId?: number // PGS only
  compositionState?: number // PGS composition state / DVB page state
  language?: string | null // VobSub only
  trackId?: string | null // VobSub only
  filePosition?: number // VobSub only
}
```

---

## `SubtitleRendererStats`

```ts
interface SubtitleRendererStats {
  framesRendered: number
  framesDropped: number
  avgRenderTime: number // ms
  maxRenderTime: number // ms
  minRenderTime: number // ms
  lastRenderTime: number // ms; presentation latency on worker-offscreen, UI-thread render cost otherwise
  renderFps: number
  usingWorker: boolean
  cachedFrames: number
  pendingRenders: number
  totalEntries: number
  currentIndex: number
  syncMode: 'video-frame' | 'animation-frame'
}
```

`getLastRenderInfo()` returns `null` until a render attempt has been recorded in `debug` mode.

---

## Creating & Encoding (`libbitsub/encode`)

Subpath export for creating graphical subtitles (PGS, VobSub, Matroska `.mks` `S_VOBSUB`, DVB-SUB), rasterizing SRT / WebVTT / full ASS/SSA / plain text, and cross-format transcoding.

- Root `libbitsub` (`pkg/` and `pkg-compat/`) remains strictly decode-only with zero bundle overhead.
- `libbitsub/encode` uses a dedicated modern-only WASM build (`pkg-encode/`, WebAssembly reference types & multi-value; no `pkg-compat/` fallback).

### Exports

| Export                       | Signature / Kind                                                                                  | Notes                                                                                     |
| ---------------------------- | ------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| `initEncodeWasm`             | `(wasmSource?: string \| URL \| Uint8Array \| ArrayBuffer) => Promise<void>`                      | Initializes `pkg-encode/` WASM. Called automatically by async helpers; safe to call once. |
| `isEncodeWasmInitialized`    | `() => boolean`                                                                                   | Reports whether the encode WASM module is ready.                                          |
| `getEncodeWasm`              | `() => EncodeWasmModule`                                                                          | Returns the initialized `pkg-encode/` WASM bindings object.                               |
| `getEncodeWasmUrl`           | `() => string`                                                                                    | Resolved URL to `pkg-encode/libbitsub_encode_bg.wasm`.                                    |
| `getEncodeWasmGlueUrl`       | `() => string`                                                                                    | Resolved URL to `pkg-encode/libbitsub_encode.js`.                                         |
| `PgsEncoder`                 | `class`                                                                                           | Stateful / incremental Blu-ray PGS (`.sup`) encoder.                                      |
| `VobSubEncoder`              | `class`                                                                                           | Stateful VobSub (`.idx` + `.sub`) and raw `S_VOBSUB` track encoder.                       |
| `MksEncoder`                 | `class`                                                                                           | Stateful single- and multi-track Matroska `.mks` (`S_VOBSUB`) container writer.           |
| `DvbEncoder`                 | `class`                                                                                           | Stateful / incremental ETSI EN 300 743 DVB-SUB encoder.                                   |
| `TextSubtitleEngine`         | `class`                                                                                           | Pure-Rust text shaping & SRT / WebVTT / ASS / plain-cue rasterization engine.             |
| `encodePgs`                  | `(cues, options?) => Promise<Uint8Array>`                                                         | One-shot Blu-ray PGS (`.sup`) encoder (`PgsEncodeOptions & EncodeExecutionOptions`).      |
| `encodeVobSub`               | `(cues, options?) => Promise<EncodedVobSub>`                                                      | One-shot VobSub `.idx` + `.sub` encoder (`VobSubEncodeOptions & EncodeExecutionOptions`). |
| `encodeVobSubRawTrack`       | `(cues, options?) => Promise<RawVobSubTrack>`                                                     | One-shot stripped `CodecPrivate` + raw SPU packets (`S_VOBSUB`).                          |
| `encodeVobSubMks`            | `(cues, options?) => Promise<Uint8Array>`                                                         | One-shot single-track `.mks` (`S_VOBSUB`) writer.                                         |
| `encodeVobSubMksMulti`       | `(tracks, options?) => Promise<Uint8Array>`                                                       | One-shot multi-track `.mks` (`S_VOBSUB`) writer with interleaved clusters.                |
| `encodeDvb`                  | `(cues, options?) => Promise<Uint8Array>`                                                         | One-shot DVB-SUB encoder (`pes`, `dv`, or `raw` framing).                                 |
| `encodeDvbRawPackets`        | `(cues, options?) => Promise<DvbRawCuePacket[]>`                                                  | One-shot timed DVB-SUB PES data-field packets (with `segmentsOnly` for `S_DVBSUB`).       |
| `encodeTextToPgs`            | `(input, options?) => Promise<Uint8Array>`                                                        | Parse SRT / WebVTT / ASS, rasterize, and encode to PGS (`.sup`).                          |
| `encodeTextToVobSub`         | `(input, options?) => Promise<EncodedVobSub>`                                                     | Parse SRT / WebVTT / ASS, rasterize, and encode to VobSub (`.idx` + `.sub`).              |
| `encodeTextToMks`            | `(input, options?) => Promise<Uint8Array>`                                                        | Parse SRT / WebVTT / ASS, rasterize, and encode to Matroska `.mks` (`S_VOBSUB`).          |
| `encodeTextToDvb`            | `(input, options?) => Promise<Uint8Array>`                                                        | Parse SRT / WebVTT / ASS, rasterize, and encode to DVB-SUB.                               |
| `transcodeSubtitles`         | `(source: TranscodeSource, target: 'pgs' \| 'vobsub' \| 'mks' \| 'dvb', options?) => Promise<...>` | Cross-format transcoder between PGS, VobSub, `.mks`, and DVB-SUB.                         |
| `SubtitleEncoderWorker`      | `class`                                                                                           | Reusable Web Worker client for off-main-thread encoding with progress & `AbortSignal`.    |
| `isEncodeWorkerAvailable`    | `() => boolean`                                                                                   | Reports whether browser Web Worker offloading is supported in the current runtime.        |
| `getSharedEncodeWorker`      | `() => SubtitleEncoderWorker`                                                                     | Returns the lazily created shared `SubtitleEncoderWorker` instance.                       |
| `disposeSharedEncodeWorker`  | `() => void`                                                                                      | Terminates and releases the shared `SubtitleEncoderWorker` instance.                      |

Subpath exports in `package.json`: `"./encode"` and `"./pkg-encode"` (pointing to `pkg-encode/libbitsub_encode.js`).

### Stateful encoders

Call `await initEncodeWasm()` before instantiating stateful encoder classes directly (one-shot async functions initialize automatically). Always call `dispose()` if discarding an encoder without calling `finish()`.

#### `PgsEncoder`

```ts
const encoder = new PgsEncoder(options?: PgsEncodeOptions)
encoder.addCue(cue: EncodeCueInput): void
encoder.encodeCue(cue: EncodeCueInput): Uint8Array // incremental Display Set(s) + clear
encoder.finish(): Uint8Array
encoder.dispose(): void
```

#### `VobSubEncoder`

```ts
const encoder = new VobSubEncoder(options?: VobSubEncodeOptions)
encoder.addCue(cue: EncodeCueInput): void
encoder.finish(): EncodedVobSub
encoder.finishRawTrack(): RawVobSubTrack
encoder.dispose(): void
```

#### `MksEncoder`

```ts
const encoder = new MksEncoder(options?: MksEncodeOptions)
encoder.addTrack(track: MksTrackInput): void
encoder.finish(): Uint8Array
encoder.dispose(): void
```

#### `DvbEncoder`

```ts
const encoder = new DvbEncoder(options?: DvbEncodeOptions)
encoder.addCue(cue: EncodeCueInput): void
encoder.encodeCue(cue: EncodeCueInput): Uint8Array // incremental Display Set + clear
encoder.finish(): Uint8Array
encoder.finishRawPackets(): DvbRawCuePacket[]
encoder.dispose(): void
```

#### `TextSubtitleEngine`

```ts
const engine = new TextSubtitleEngine()
engine.addFontData(fontData: Uint8Array | ArrayBuffer): number // returns loaded face count
engine.fontCount: number
engine.renderText(input: string, format?: TextFormat, renderOptions?: TextRenderOptions): RenderedTextCue[]
engine.renderPlainCues(cues: PlainTextCueInput[], renderOptions?: TextRenderOptions): RenderedTextCue[]
engine.encodeTextToPgs(input: string, format?: TextFormat, renderOptions?: TextRenderOptions, formatOptions?: PgsEncodeOptions): Uint8Array
engine.encodeTextToVobSub(input: string, format?: TextFormat, renderOptions?: TextRenderOptions, formatOptions?: VobSubEncodeOptions): EncodedVobSub
engine.encodeTextToMks(input: string, format?: TextFormat, renderOptions?: TextRenderOptions, formatOptions?: VobSubEncodeOptions): Uint8Array
engine.encodeTextToDvb(input: string, format?: TextFormat, renderOptions?: TextRenderOptions, formatOptions?: DvbEncodeOptions): Uint8Array
engine.encodePlainCuesToPgs(cues: PlainTextCueInput[], renderOptions?: TextRenderOptions, formatOptions?: PgsEncodeOptions): Uint8Array
engine.encodePlainCuesToVobSub(cues: PlainTextCueInput[], renderOptions?: TextRenderOptions, formatOptions?: VobSubEncodeOptions): EncodedVobSub
engine.encodePlainCuesToMks(cues: PlainTextCueInput[], renderOptions?: TextRenderOptions, formatOptions?: VobSubEncodeOptions): Uint8Array
engine.encodePlainCuesToDvb(cues: PlainTextCueInput[], renderOptions?: TextRenderOptions, formatOptions?: DvbEncodeOptions): Uint8Array
engine.dispose(): void
```

In browsers and WASM runtimes, supply at least one TTF/OTF/TTC font via `addFontData()` before rendering text. Pure ASS `\p` vector drawing scripts render without any loaded fonts.

### One-shot text & transcoding options

- `encodeTextToPgs(input, { format?, fonts?, render?, pgs?, useWorker?, onProgress?, signal? })`
- `encodeTextToVobSub(input, { format?, fonts?, render?, vobsub?, useWorker?, onProgress?, signal? })`
- `encodeTextToMks(input, { format?, fonts?, render?, vobsub?, mks?, useWorker?, onProgress?, signal? })`
- `encodeTextToDvb(input, { format?, fonts?, render?, dvb?, useWorker?, onProgress?, signal? })`
- `transcodeSubtitles(source: TranscodeSource, target: 'pgs' | 'vobsub' | 'mks' | 'dvb', options?)`

```ts
type TranscodeSource =
  | { format: 'pgs' | 'mks' | 'dvb'; data: Uint8Array | ArrayBuffer }
  | { format: 'vobsub'; idxContent: string; subData: Uint8Array | ArrayBuffer }
  | OpenedSubtitles
```

### Worker offloading (`SubtitleEncoderWorker`)

One-shot async helpers accept `EncodeExecutionOptions` merged into their options object:

```ts
interface EncodeProgressEvent {
  phase: 'init' | 'render' | 'encode' | 'mux' | 'transcode' | 'done'
  completed: number
  total: number
  ratio: number
}

interface EncodeExecutionOptions {
  useWorker?: boolean // offload to Web Worker when available; falls back to main thread in Node/Bun/SSR
  onProgress?: (event: EncodeProgressEvent) => void
  signal?: AbortSignal // cancels pending/in-flight work with an AbortError
}
```

For repeated jobs in a browser, reuse a worker via `getSharedEncodeWorker()` (released with `disposeSharedEncodeWorker()`) or instantiate `new SubtitleEncoderWorker()` and call `worker.dispose()` when finished.

### Option and data types

```ts
type ColorMatrix = 'auto' | 'bt709-limited' | 'bt601-limited' | 'bt601-full'
type DitherMode = 'none' | 'floyd-steinberg'
type TimelineMode = 'flatten-overlaps' | 'reject-overlaps'
type PgsFrameRate = '23.976' | '24' | '25' | '29.97' | '50' | '59.94' | '60'
type DvbBitDepth = 2 | 4 | 8
type DvbFraming = 'pes' | 'dv' | 'raw'
type MksCompression = 'zlib' | 'none'
type TextFormat = 'plain' | 'srt' | 'vtt' | 'ass'

type BitmapSource =
  | Uint8Array
  | Uint8ClampedArray
  | ImageData
  | HTMLCanvasElement
  | OffscreenCanvas

type EncodeRegionInput =
  | { x: number; y: number; width?: number; height?: number; rgba: BitmapSource }
  | { x: number; y: number; width: number; height: number; indices: Uint8Array; palette: Uint8Array }

interface FadeSpec {
  fadeInMs: number
  fadeOutMs: number
}

interface EncodeCueInput {
  startMs: number
  endMs: number
  regions?: EncodeRegionInput[]
  subtitleData?: SubtitleData // optional direct input from libbitsub decoders
  forced?: boolean
  fade?: FadeSpec
}

interface PgsEncodeOptions {
  screenWidth?: number // default 1920
  screenHeight?: number // default 1080
  frameRate?: PgsFrameRate // default '23.976'
  colorMatrix?: ColorMatrix // default 'auto' (BT.709 limited for >576p, BT.601 limited for <=576p)
  dither?: DitherMode // default 'none'
  timelineMode?: TimelineMode // default 'flatten-overlaps'
  strictBluray?: boolean // default true
  paletteFadeFps?: number // defaults to frameRate
}

interface VobSubEncodeOptions {
  screenWidth?: number // default 720
  screenHeight?: number // default 480
  language?: string // ISO 639-1, default 'en'
  trackIndex?: number // 0..31, default 0
  palette?: Uint8Array // optional 48-byte RGB palette (16 * 3)
  dither?: DitherMode // default 'none'
  timelineMode?: TimelineMode // default 'flatten-overlaps'
  allowChgColcon?: boolean // default true
  evenHeight?: boolean // default true
  maxSpuBytes?: number // default 65526 (use 53220 for strict DVD-Video)
}

interface MksEncodeOptions {
  muxingApp?: string
  writingApp?: string
  defaultCompression?: MksCompression // default 'zlib'
}

interface MksTrackInput {
  cues: EncodeCueInput[]
  options?: VobSubEncodeOptions
  trackName?: string
  languageBcp47?: string
  isDefault?: boolean
  isForced?: boolean
  compression?: MksCompression // default 'zlib'
}

interface DvbEncodeOptions {
  screenWidth?: number // default 1920
  screenHeight?: number // default 1080
  bitDepth?: DvbBitDepth // default 8
  framing?: DvbFraming // default 'pes'
  pageId?: number // default 1
  emitDds?: boolean // auto-emits when screen != 720x576 if omitted
  colorMatrix?: ColorMatrix // default 'auto' (BT.601 limited)
  dither?: DitherMode // default 'none'
  timelineMode?: TimelineMode // default 'flatten-overlaps'
  evenHeight?: boolean // default true
}

interface EncodedVobSub {
  idx: string
  sub: Uint8Array
  palette: Uint8Array // 48 bytes (16 * RGB)
}

interface RawVobSubPacket {
  startMs: number
  durationMs: number
  spu: Uint8Array
  forced: boolean
}

interface RawVobSubTrack {
  codecPrivate: string
  palette: Uint8Array
  language: string
  packets: RawVobSubPacket[]
}

interface DvbRawCuePacket {
  ptsMs: number
  payload: Uint8Array // PES data field (0x20 0x00 ... 0xFF)
  segmentsOnly: Uint8Array // raw ETSI segments starting at 0x0F (for S_DVBSUB)
}

interface TextStyleOptions {
  fontName?: string
  fontSize?: number
  primaryColor?: [number, number, number, number]
  secondaryColor?: [number, number, number, number]
  outlineColor?: [number, number, number, number]
  backColor?: [number, number, number, number]
  bold?: number | boolean
  italic?: boolean
  underline?: boolean
  strikeout?: boolean
  outline?: number
  shadow?: number
  alignment?: number // ASS numpad 1..9 (default 2)
  marginL?: number
  marginR?: number
  marginV?: number
}

interface TextRenderOptions {
  screenWidth?: number // default 1920
  screenHeight?: number // default 1080
  animationFps?: number // default 23.976 (0 = static midpoint)
  optimizeSimpleFade?: boolean // default true for PGS
  defaultStyle?: TextStyleOptions
  fallbackFontFamilies?: string[]
}

interface PlainTextCueInput {
  startMs: number
  endMs: number
  text: string
  style?: TextStyleOptions
  forced?: boolean
}
```
