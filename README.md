# libbit(map)sub

High-performance WASM renderer for graphical subtitles (PGS, VobSub, DVB-SUB, and MKS-embedded VobSub), written in Rust.

Started as a fork of Arcus92's [libpgs-js](https://github.com/Arcus92/libpgs-js), this project was reworked for higher performance and broader format support. It keeps the familiar high-level PGS-oriented API while adding a lower-level parser surface, VobSub support, GPU backends, and worker-backed rendering.

## Features

- PGS (Blu-ray) subtitle parsing and rendering (1-pass RLE decoding, Rust-side tight cropping, and incremental `O(N)` streaming `feed()`)
- VobSub (DVD) subtitle parsing and rendering (bit-exact two-tier debanding, span-split `CHG_COLCON`, and IDX-guided on-demand HTTP Range loading)
- DVB-SUB (ETSI EN 300 743) lazy-indexed parsing and rendering via PES/ES and `"DV"` PTS-framed dumps (64-bit buffered RLE and `O(1)` non-PES noise draining)
- Matroska `.mks` lazy single-pass indexing for embedded `S_VOBSUB` tracks with on-demand zlib inflation and `BlockDuration` timing
- Dual WASM builds: `opt-level = 3` + SIMD128 (`pkg/`) with automatic MVP fallback (`pkg-compat/`)
- WebGPU, WebGL2 (grow-only texture pooling + hardware premultiplication), Worker OffscreenCanvas (zero-copy WASM views + LRU cache), and Canvas2D (dirty-rect clearing) rendering with automatic fallback
- Worker-backed parsing/rendering with latest-wins scrub coalescing, forward-first prefetching, and paused idle scheduler suspension
- Streaming-first HTTP loading with automatic `Range` resume-on-drop, progressive TTFC presentation before EOF, and IDX-guided on-demand Range loading for large `.sub` assets
- Rich layout controls: scale, aspect mode, horizontal/vertical offsets, alignment, bottom padding, safe area, opacity
- Cue metadata (with header-only `{ includeBounds: false }` fast path) and parser introspection APIs
- Rendered-frame export helpers for ImageData, ImageBitmap, Blob, and custom canvas targets
- LRU frame caching (retained across seeks) and prefetch control across high-level renderers and low-level parsers
- Automatic format detection and unified loading helpers
- First-class diagnostics with structured error codes, warning hooks, and render/cache snapshots
- TypeScript support with exported event and metadata types
- Optional player integrations for Video.js, Shaka Player, hls.js, and React (in-place runtime updates in `useBitSub`; core stays dependency-free)
- Optional modern-WASM subtitle creation and encoding via `libbitsub/encode` (PGS, VobSub, multi-track `.mks`, DVB-SUB, per-glyph & animation-cached SRT/WebVTT/full ASS rasterization, and lossless indexed cross-format transcoding) without adding any bytes to the decode-only root bundle

## Showcase

### PGS

https://gist.github.com/user-attachments/assets/55ac8e11-1964-4fb9-923e-dcac82dc7703

### VobSub

https://gist.github.com/user-attachments/assets/a89ae9fe-23e4-4bc3-8cad-16a3f0fea665

### Live demo

https://libbitsub.altqx.com

## Installation

For pure Rust parser/rendering logic:

```toml
[dependencies]
libbitsub-core = "2.0.2"
```

For WASM bindings from Rust:

```toml
[dependencies]
libbitsub = "2.0.2"
```

For JavaScript package managers:

```bash
npm install libbitsub
# or
bun add libbitsub
```

For JSR:

```bash
deno add jsr:@altq/libbitsub
```

## Worker setup

In most bundler-based projects, no manual worker setup is required. `libbitsub` now resolves the WASM asset relative to the package module URL, so bundlers such as Vite, webpack, and Rollup can emit the asset automatically.

If your app serves package files in a way that does not expose that emitted WASM asset to the browser, you can still provide the legacy public fallback by copying the WASM file and its JS glue to `/libbitsub/`:

```bash
mkdir -p public/libbitsub/compat
cp node_modules/libbitsub/pkg/libbitsub_bg.wasm node_modules/libbitsub/pkg/libbitsub.js node_modules/libbitsub/pkg/libbitsub.classic.js public/libbitsub/
cp node_modules/libbitsub/pkg-compat/libbitsub_bg.wasm node_modules/libbitsub/pkg-compat/libbitsub.js node_modules/libbitsub/pkg-compat/libbitsub.classic.js public/libbitsub/compat/
```

The package ships two decode WASM builds. `pkg/` is compiled with `opt-level = 3` and WebAssembly SIMD128, requiring reference types, multi-value, and SIMD128 (Chrome 96+, Firefox 89+, Safari 16.4+). `pkg-compat/` is a WebAssembly MVP build (`0` SIMD instructions) for older engines (Safari 15–16.3, Firefox 79–88, and Chromium 57–95, covering Tizen 5.0–7.0 and webOS 5–23). libbitsub validates these features at runtime and picks the right build automatically; `getWasmVariant()` returns `'modern'` or `'compat'`.

The worker is still created inline. `workerUrl` remains in the option type only for compatibility and does not change runtime behavior.

## Building from source

Prerequisites:

- Rust
- wasm-pack
- Bun

```bash
cargo install wasm-pack
bun run build
```

## Quick start

The WASM module initializes automatically — high-level renderers call `initWasm()` internally, and importing the library triggers a non-blocking pre-init in browser environments. You can use renderers directly without any setup:

```ts
import { PgsRenderer } from 'libbitsub'

const renderer = new PgsRenderer({ video: videoElement, subUrl: '/subtitles/movie.sup' })
```

For low-level parsers, you can optionally `await initWasm()` to ensure WASM is ready before calling parser methods:

```ts
import { initWasm, PgsParser } from 'libbitsub'

await initWasm()
const parser = new PgsParser()
```

Calling `initWasm()` multiple times is safe (it deduplicates).

### Worker prewarm (TV / players)

On devices where the first subtitle track switch should not pay worker + WASM startup cost (for example TV apps), prewarm the shared parsing worker during app startup:

```ts
import { warmup, ready, PgsRenderer } from 'libbitsub'

// Fire-and-forget at app boot (safe to call multiple times).
void warmup()

// Before the user changes tracks, ensure the worker is ready.
await ready()

const renderer = new PgsRenderer({ video: videoElement, subContent: trackBytes })
```

`warmup()` and `ready()` share a single worker-init promise with renderer creation. The shared worker is only published after in-worker WASM initialization succeeds. When Web Workers are unavailable, both resolve immediately and renderers use the main thread.

### Range / streaming loads (TV / slow networks)

URL-based loads (`subUrl` / `idxUrl`) use progressive streaming by default:

- **PGS (`.sup`) & DVB**: start a single streaming `GET` immediately (overlapping worker bootstrap), coalesce small chunks with zero full-file assembly buffer (`assemble: false`), feed chunks incrementally into the parser, and begin presenting cues as soon as the first chunk is indexed—before EOF. On transient mid-stream drops, the loader retries with `Range: bytes=<offset>-` resume (with `ETag`/`Last-Modified` validation and `onReset` safety) when `rangeRequests` is enabled.
- **VobSub (`.idx` + `.sub`)**: fetch `.idx` and probe `.sub` Range support in parallel. When the origin supports `206 Partial Content`, `.sub` is `>= 1 MiB`, and `.idx` has valid monotonic `filepos` offsets, **IDX-guided on-demand HTTP Range loading** fetches coalesced 256 KiB byte windows only for active/seeked cues (backed by a 32 MiB LRU sparse store) and refines cue end times from `STP_DSP` packets—falling back seamlessly to a streaming full download on small files or non-Range origins.
- **MKS**: stream-download the container, then run single-pass lazy EBML indexing with on-demand zlib cue decompression and `BlockDuration` timing.
- **In-memory** `subContent` / `idxContent` remains the direct full-buffer path (released after load completion to minimize heap retention).

```ts
import { PgsRenderer } from 'libbitsub'

const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  // streamingLoad: true,  // default — single streaming GET + progressive TTFC
  // rangeRequests: true,  // default — enables drop resume & VobSub IDX on-demand Range
  onEvent: (event) => {
    if (event.type === 'load-progress') {
      console.log(event.strategy, event.loadedBytes, event.totalBytes, event.indexedCues)
    }
    if (event.type === 'indexed') {
      console.log('cues ready', event.metadata.cueCount, event.partial ? '(partial)' : '(final)')
    }
  }
})
```

Disable progressive behavior when you want a single blocking GET without Range resume or on-demand loading:

```ts
new PgsRenderer({ video, subUrl, streamingLoad: false, rangeRequests: false })
```

Low-level helpers are also exported: `probeRangeSupport()`, `fetchSubtitleAsset()` (streaming `GET` by default; pass `{ preferRange: true }` to request bounded parallel range windows, or `{ assemble: false }` for zero-buffer streaming), and `fetchSubtitleText()`.

## Player integrations

Optional adapters ship as **subpath exports**. They wrap the high-level renderers for common players while keeping the core package free of player/React dependencies (peer deps are optional and only needed when you import that adapter).

| Import                   | Adapter                                  | Optional peer       |
| ------------------------ | ---------------------------------------- | ------------------- |
| `libbitsub/videojs`      | Video.js plugin (`registerBitSubPlugin`) | `video.js` >= 7     |
| `libbitsub/shaka`        | `attachBitSubToShaka(player, options)`   | `shaka-player` >= 4 |
| `libbitsub/hlsjs`        | `attachBitSubToHls(hls, options)`        | `hls.js` >= 1       |
| `libbitsub/react`        | `useBitSub` / `BitSubOverlay`            | `react` >= 18       |
| `libbitsub/integrations` | Shared `attachBitSub` controller         | —                   |

Copy-paste recipes live under [`examples/`](./examples).

### Video.js

```ts
import videojs from 'video.js'
import { registerBitSubPlugin } from 'libbitsub/videojs'

registerBitSubPlugin(videojs)
const player = videojs('my-video')
const bitsub = player.bitsub({ subUrl: '/subs/movie.sup' })
bitsub.load({ subUrl: '/subs/other.sup' })
```

### Shaka Player

```ts
import { attachBitSubToShaka } from 'libbitsub/shaka'

const bitsub = attachBitSubToShaka(player, { subUrl: '/subs/movie.sup' })
// later
bitsub.dispose()
```

### hls.js

```ts
import Hls from 'hls.js'
import { attachBitSubToHls } from 'libbitsub/hlsjs'

const hls = new Hls()
hls.loadSource(url)
hls.attachMedia(video)
const bitsub = attachBitSubToHls(hls, { subUrl: '/subs/movie.sup' })
```

### React

```tsx
import { useRef } from 'react'
import { useBitSub } from 'libbitsub/react'

function Player({ src, subUrl }: { src: string; subUrl: string }) {
  const videoRef = useRef<HTMLVideoElement>(null)
  useBitSub(videoRef, { subUrl })
  return (
    <div style={{ position: 'relative' }}>
      <video ref={videoRef} src={src} controls playsInline />
    </div>
  )
}
```

Bitmap PGS/VobSub/MKS tracks are external canvas overlays, not native HTML/TextTrack entries. Updating runtime options (`displaySettings`, `timeOffset`, `cacheLimit`, `prefetchWindow`, `debug`) in `useBitSub` applies in-place without tearing down or re-fetching the renderer, while swapping `subContent` or `idxContent` buffer references reloads the track cleanly. Prefer deep imports so unused adapters stay out of your bundle.

## High-level video renderers

The high-level API manages subtitle loading, canvas overlay creation, playback sync, resize handling, worker usage, and renderer fallback.

### PGS renderer

```ts
import { PgsRenderer } from 'libbitsub'

const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  debug: true,
  displaySettings: {
    scale: 1.1,
    aspectMode: 'stretch',
    bottomPadding: 4,
    safeArea: 5
  },
  cacheLimit: 32,
  prefetchWindow: { before: 1, after: 2 },
  frameAwareSync: true,
  onWarning: (warning) => {
    console.warn(warning.code, warning.message, warning.details)
  },
  onEvent: (event) => {
    if (event.type === 'worker-state') {
      console.log('worker', event.ready ? 'ready' : 'starting', event.sessionId)
    }
  }
})

renderer.dispose()
```

Mount into a fullscreen shell or Shadow DOM root, reuse a player-owned canvas,
cap high-DPI backing-store cost, or bypass automatic backend selection:

```ts
const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  container: shadowRoot, // HTMLElement or ShadowRoot; defaults to video.parentElement
  canvas: playerOverlayCanvas, // optional; remains mounted after dispose()
  devicePixelRatioCap: 2,
  backend: 'webgl2' // 'auto' | 'webgpu' | 'webgl2' | 'worker-offscreen' | 'canvas2d'
})
```

An explicitly requested GPU or worker backend falls back to Canvas2D if it cannot
initialize. A supplied `container` takes precedence over the canvas's current parent;
without one, an already-mounted caller canvas stays in its existing host. Automatic
selection does not transfer a caller-owned canvas to a worker; request
`backend: 'worker-offscreen'` explicitly to allow that ownership transfer.

Frame-aware synchronization is enabled by default. On browsers with
`requestVideoFrameCallback()`, cue lookup uses the `mediaTime` of the frame sent
to the compositor instead of polling `video.currentTime`. The scheduler falls
back to `requestAnimationFrame()` automatically when frame callbacks are unavailable
or stop arriving during advancing playback, and suspends callbacks and watchdogs
automatically while the video is paused or ended for zero idle wakeups; set
`frameAwareSync: false` to force the `requestAnimationFrame` compatibility path.
The active path is available as `renderer.getSynchronizationMode()` and as
`getStats().syncMode`.

### VobSub renderer

```ts
import { VobSubRenderer } from 'libbitsub'

const renderer = new VobSubRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sub',
  idxUrl: '/subtitles/movie.idx'
})

const mksRenderer = new VobSubRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.mks',
  fileName: 'movie.mks'
})

renderer.setDebandThreshold(64)
renderer.setDebandRange(15)
```

### DVB renderer

```ts
import { DvbRenderer } from 'libbitsub'

const renderer = new DvbRenderer({
  video: videoElement,
  subUrl: '/subtitles/track.dvb'
})
```

DVB dumps use libbitsub framing:

```
"DV" | pts_90k_be_u32 | payload_len_be_u32 | payload…
```

`payload` is a PES data field (`0x20 0x00 …`) or raw segments (`sync_byte 0x0F`). Concatenated MPEG PES packets (`00 00 01 BD`) with PTS are also accepted.

The DVB decoder renders bitmap object coding method 0. Character-string and reserved object coding methods are ignored.

### Live / push streams

PGS and DVB renderers can start without a URL or in-memory subtitle file. Push transport or demuxer chunks as they arrive; calls are processed in order even when they are made before renderer initialization completes.

```ts
import { DvbRenderer } from 'libbitsub'

const renderer = new DvbRenderer({ video: videoElement })

const added = await renderer.append(dvbPesChunk) // newly indexed cues
const total = await renderer.flush() // finalize trailing input; total indexed cues

await renderer.reset() // clear cues/caches/display, then reuse the same renderer
await renderer.append(nextChannelChunk)
```

`append()` accepts `Uint8Array` or `ArrayBuffer` without detaching the caller's buffer. `flush()` discards incomplete trailing bytes; later appends are still accepted. `reset()` keeps the canvas, worker session, render loop, and configuration alive while clearing the stream state. VobSub does not expose the push API because it depends on its `.idx`/container index.

### Automatic format detection

```ts
import { createAutoSubtitleRenderer } from 'libbitsub'

const renderer = createAutoSubtitleRenderer({
  video: videoElement,
  subUrl: '/subtitles/track.sup',
  fileName: 'track.sup'
})
```

Automatic detection uses file hints when available and otherwise inspects the binary payload. `.idx` / `idxContent` still means VobSub. Bare `.sub` is content-probed for DVB before VobSub. `.mks` sources are treated as VobSub only when they contain an embedded `S_VOBSUB` track. If the format cannot be identified confidently, it throws instead of silently forcing a parser.

## Layout controls

Both `PgsRenderer` and `VobSubRenderer` support runtime layout changes:

```ts
renderer.setDisplaySettings({
  scale: 1.2,
  aspectMode: 'stretch',
  verticalOffset: -8,
  horizontalOffset: 2,
  horizontalAlign: 'center',
  bottomPadding: 6,
  safeArea: 5,
  opacity: 0.92
})

const settings = renderer.getDisplaySettings()
renderer.resetDisplaySettings()
```

`aspectMode` controls how the subtitle track's own presentation size is mapped into the video content box:

- `stretch` default behavior, scales X/Y independently.
- `contain` preserves subtitle bitmap shape and fits the track inside the visible video box.
- `cover` preserves subtitle bitmap shape while filling the video box.

`SubtitleDisplaySettings`:

| Field              | Type                                | Range / values | Meaning                                                        |
| ------------------ | ----------------------------------- | -------------- | -------------------------------------------------------------- |
| `scale`            | number                              | `0.1` to `3.0` | Overall subtitle scale                                         |
| `aspectMode`       | `'stretch' \| 'contain' \| 'cover'` | fixed set      | How subtitle screen coordinates map into the visible video box |
| `verticalOffset`   | number                              | `-50` to `50`  | Vertical movement as percent of video height                   |
| `horizontalOffset` | number                              | `-50` to `50`  | Horizontal movement as percent of video width                  |
| `horizontalAlign`  | `'left' \| 'center' \| 'right'`     | fixed set      | Anchor used when scaling subtitle groups                       |
| `bottomPadding`    | number                              | `0` to `50`    | Extra padding from the bottom edge                             |
| `safeArea`         | number                              | `0` to `25`    | Clamp subtitles inside a video-safe area                       |
| `opacity`          | number                              | `0.0` to `1.0` | Global subtitle opacity                                        |

## Metadata and introspection

High-level renderers expose parser and cue metadata:

```ts
const metadata = renderer.getMetadata()
const currentCue = renderer.getCurrentCueMetadata()
const cue42 = renderer.getCueMetadata(42)
const stats = renderer.getStats()
const cache = renderer.getCacheStats()
const lastRender = renderer.getLastRenderInfo()
```

Low-level parsers expose the same model:

```ts
import { PgsParser, UnifiedSubtitleParser, VobSubParserLowLevel, openSubtitles } from 'libbitsub'

const vob = new VobSubParserLowLevel()
vob.loadFromMks(new Uint8Array(mksBuffer))

const parser = new UnifiedSubtitleParser()
const detected = parser.loadAuto({ data: subtitleBytes, fileName: 'track.mks' })

const opened = await openSubtitles({ data: subtitleBytes, fileName: 'track.mks' })

console.log(detected)
console.log(parser.getMetadata())
console.log(parser.getCueMetadata(0))
console.log(opened.format)
opened.dispose()
```

Metadata includes:

- Track format, cue count, and presentation size
- Cue start/end time and duration
- Rendered cue bounds when available
- PGS composition count, palette ID, composition state
- VobSub language, track ID, IDX metadata presence, file position where available

## One-shot auto API

If you do not care whether the input is PGS or VobSub and only want one stable low-level surface, use `openSubtitles()`.

```ts
import { openSubtitles } from 'libbitsub'

const subtitles = await openSubtitles({
  data: subtitleBytes,
  fileName: 'track.sup'
})

console.log(subtitles.format)
console.log(subtitles.metadata)
console.log(subtitles.timestamps)

const frame = subtitles.renderAtTimestamp(120.5)
const rendered = subtitles.renderFrameDataAtTimestamp(120.5)
const cue = subtitles.getCueMetadata(0)

subtitles.dispose()
```

`openSubtitles()` initializes WASM for you, auto-detects the format, loads the subtitle source, and returns a normalized handle with snapshot properties plus shared low-level helpers such as `renderAtIndex()`, `renderAtTimestamp()`, `renderFrameDataAtIndex()`, `renderFrameDataAtTimestamp()`, `getCueMetadata()`, `getLastRenderIssue()`, `clearCache()`, and `dispose()`.

Like `UnifiedSubtitleParser.loadAuto()`, this is a low-level in-memory API: pass binary subtitle content via `data` or `subData`, and optionally include `fileName`, `idxContent`, `idxUrl`, or `subUrl` as format hints or companion metadata.

## Frame export helpers

Low-level parser output can be flattened into a single exportable frame for previews, editors, snapshots, fixture generation, or visual diffing.

```ts
import { PgsParser, initWasm, renderFrameData, toBlob, toCanvas, toImageBitmap } from 'libbitsub'

await initWasm()

const parser = new PgsParser()
parser.load(new Uint8Array(arrayBuffer))

const subtitleFrame = parser.renderAtTimestamp(120.5)
const rendered = subtitleFrame ? renderFrameData(subtitleFrame, { crop: 'bounds' }) : null

if (rendered) {
  const canvas = toCanvas(rendered)
  const bitmap = await toImageBitmap(rendered)
  const pngBlob = await toBlob(rendered)

  console.log({
    width: rendered.imageData.width,
    height: rendered.imageData.height,
    offsetX: rendered.offsetX,
    offsetY: rendered.offsetY,
    bounds: rendered.bounds,
    canvas,
    bitmap,
    pngBlob
  })
}
```

Parser convenience methods avoid the extra `renderAtTimestamp()` step:

```ts
const rendered = parser.renderFrameDataAtTimestamp(120.5)
const fullScreenFrame = parser.renderFrameDataAtIndex(42, { crop: 'screen' })
```

Cropping modes:

- `bounds` is the default. It returns a tightly cropped composed image and records where that image belongs in the original subtitle presentation area via `offsetX` and `offsetY`.
- `screen` preserves the full subtitle presentation dimensions, which is useful when you need stable frame sizes for test fixtures or when drawing into a presentation-sized surface.

Drawing behavior:

- `toCanvas(frame)` creates a new canvas sized to the rendered export.
- Passing an existing canvas target resizes it by default before drawing.
- Passing an existing 2D context draws in place by default, which is useful when you want subtitles composited into your own pre-sized surface.

## Diagnostics mode

Enable `debug: true` on high-level renderers when you need richer field diagnostics for malformed subtitle files. In debug mode, libbitsub records the most recent render attempt and emits structured warnings in addition to the existing lifecycle events.

```ts
import { PgsRenderer, SubtitleDiagnosticError } from 'libbitsub'

const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  debug: true,
  onWarning: (warning) => {
    console.warn('[warning]', warning.code, warning.message, warning.details)
  },
  onError: (error) => {
    if (error instanceof SubtitleDiagnosticError) {
      console.error('[error]', error.code, error.message, error.details)
      return
    }

    console.error(error)
  }
})

console.log(renderer.getStats())
console.log(renderer.getCacheStats())
console.log(renderer.getLastRenderInfo())
```

Structured diagnostic error codes currently include:

- `UNSUPPORTED_FORMAT`
- `BAD_IDX`
- `MISSING_PALETTE`
- `TRACK_NOT_FOUND`
- `MISSING_INPUT`
- `FETCH_FAILED`
- `INVALID_SUBTITLE_DATA`
- `WORKER_FALLBACK`
- `UNKNOWN`

Warnings use a smaller code set focused on non-fatal conditions such as malformed bitmap buffers, worker fallback, progressive/Range fallback (`RANGE_FALLBACK`), and missing PGS palettes during render.

## MKS security and corruption checks

The `.mks` path validates Matroska structure before handing payloads to the VobSub decoder. Embedded subtitle blocks are size-checked, compressed blocks use bounded zlib inflation, and extracted SPU packets are rejected if their declared payload lengths or control offsets are inconsistent. Malformed or oversized `.mks` payloads fail fast instead of being partially decoded.

## Cache control and prefetching

High-level renderers retain their bounded LRU frame cache across seeks (avoiding redundant decodes on short rewinds), coalesce rapid worker scrub requests (latest-wins with monotonic epochs), and prefetch forward-first in bounded concurrent batches. Low-level parsers (`PgsParser`, `DvbParser`, `VobSubParserLowLevel`, `UnifiedSubtitleParser`, and `openSubtitles()`) also maintain a bounded 24-entry / 64 MiB LRU frame cache plus active-cue interval caching for repeated `renderAtTimestamp()` calls.

```ts
renderer.setCacheLimit(48)
renderer.setPrefetchWindow({ before: 1, after: 4 })
await renderer.prefetchRange(10, 20)
await renderer.prefetchAroundTime(videoElement.currentTime)
renderer.clearFrameCache()
```

`clearFrameCache()` clears both the renderer-side frame map and the underlying parser cache for the active session.

## Observability events

Use `onEvent` to observe renderer lifecycle and runtime behavior:

```ts
const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  onEvent: (event) => {
    switch (event.type) {
      case 'loading':
      case 'load-progress':
      case 'indexed':
      case 'loaded':
      case 'error':
      case 'warning':
      case 'renderer-change':
      case 'worker-state':
      case 'cache-change':
      case 'cue-change':
      case 'stats':
        console.log(event)
        break
    }
  }
})
```

### Example: event-driven prefetch and cue inspection

```ts
import { PgsRenderer } from 'libbitsub'

const renderer = new PgsRenderer({
  video: videoElement,
  subUrl: '/subtitles/movie.sup',
  prefetchWindow: { before: 1, after: 2 },
  onEvent: async (event) => {
    switch (event.type) {
      case 'loaded': {
        console.log('track metadata', event.metadata)
        await renderer.prefetchAroundTime(videoElement.currentTime)
        break
      }

      case 'cue-change': {
        if (!event.cue) {
          console.log('no active subtitle cue')
          break
        }

        const cue = renderer.getCueMetadata(event.cue.index)
        console.log('active cue', {
          index: cue?.index,
          startTime: cue?.startTime,
          endTime: cue?.endTime,
          bounds: cue?.bounds,
          compositionCount: cue?.compositionCount
        })
        break
      }

      case 'cache-change': {
        console.log('cache', `${event.cachedFrames}/${event.cacheLimit}`, 'pending', event.pendingRenders)
        break
      }
    }
  }
})

videoElement.addEventListener('seeked', () => {
  renderer.prefetchAroundTime(videoElement.currentTime).catch(console.error)
})

// later
renderer.dispose()
```

Emitted events:

| Event             | Payload                                                                           |
| ----------------- | --------------------------------------------------------------------------------- |
| `loading`         | subtitle format                                                                   |
| `load-progress`   | fetch strategy, `loadedBytes`, `totalBytes`, and `indexedCues`                    |
| `indexed`         | subtitle format, parser metadata, and whether indexing is `partial`               |
| `loaded`          | subtitle format and parser metadata                                               |
| `error`           | subtitle format and `SubtitleDiagnosticErrorLike`                                 |
| `warning`         | `SubtitleDiagnosticWarning`                                                       |
| `renderer-change` | active backend: `webgpu`, `webgl2`, `worker-offscreen`, or `canvas2d`             |
| `worker-state`    | whether worker mode is enabled, ready, fallback status, and the active session ID |
| `cache-change`    | cached frame count, pending renders, and configured cache limit                   |
| `cue-change`      | current cue metadata or `null` when nothing is displayed                          |
| `stats`           | periodic renderer stats snapshot                                                  |

## Performance stats

```ts
const stats = renderer.getStats()
```

`SubtitleRendererStats` includes:

- `framesRendered`
- `framesDropped`
- `avgRenderTime`
- `maxRenderTime`
- `minRenderTime`
- `lastRenderTime`
- `renderFps`
- `usingWorker`
- `cachedFrames`
- `pendingRenders`
- `totalEntries`
- `currentIndex`
- `syncMode`
- `syncMode`

`getCacheStats()` adds worker/session state for the current renderer cache, while `getLastRenderInfo()` exposes the most recent render outcome with a status of `rendered`, `cleared`, `pending`, `empty`, or `failed`.

## Low-level APIs

### PGS parser

```ts
import { PgsParser } from 'libbitsub'

const parser = new PgsParser()
parser.load(new Uint8Array(arrayBuffer))

const timestamps = parser.getTimestamps()
const frame = parser.renderAtIndex(0)
const rendered = parser.renderFrameDataAtTimestamp(120.5)
const metadata = parser.getMetadata()
const lastIssue = parser.getLastRenderIssue()
```

### VobSub parser

```ts
import { VobSubParserLowLevel } from 'libbitsub'

const parser = new VobSubParserLowLevel()
parser.loadFromData(idxContent, new Uint8Array(subArrayBuffer))
parser.setDebandEnabled(true)

const frame = parser.renderAtTimestamp(120.5)
const rendered = parser.renderFrameDataAtIndex(0, { crop: 'screen' })
const cue = parser.getCueMetadata(0)
const lastIssue = parser.getLastRenderIssue()
```

### Unified parser

```ts
import { UnifiedSubtitleParser, detectSubtitleFormat } from 'libbitsub'

const format = detectSubtitleFormat({ data: subtitleBytes, fileName: 'track.sup' })

const parser = new UnifiedSubtitleParser({
  debug: true,
  onWarning: (warning) => console.warn(warning.code, warning.message)
})
parser.loadAuto({ data: subtitleBytes, fileName: 'track.sup' })
```

## Creating & Encoding Subtitles

`libbitsub` supports creating, rasterizing, and transcoding graphical subtitles in both **Rust (`libbitsub-core`)** and **TypeScript (`libbitsub/encode`)**:

- **Zero decode-bundle overhead**: the root `libbitsub` entry point (`pkg/` and `pkg-compat/`) remains strictly decode-only.
- **Modern WASM only**: `libbitsub/encode` (also available on JSR via `jsr:@altq/libbitsub/encode`) is backed by a separate `pkg-encode/` WASM module targeting modern WebAssembly engines (no `pkg-compat/` build).

### Formats & Capabilities

- **Blu-ray PGS (`.sup`)**: batch or incremental streaming (`PgsEncoder`, `encodePgs`), automatic 255-color quantization or lossless pre-indexed pixels, multi-ODS fragmentation, strict BD-ROM 2-window compliance, and palette-only fade updates (`palette_update_flag = 0x80`).
- **VobSub (`.idx` + `.sub`) & raw `S_VOBSUB`**: global 16-color palette derivation, per-cue 2-bit interlaced RLE, and automatic DVD `CHG_COLCON` (`0x07`) multi-band overrides when cues need >4 colors (`VobSubEncoder`, `encodeVobSub`, `encodeVobSubRawTrack`).
- **Matroska `.mks` (`S_VOBSUB`)**: single-track and multi-track muxing with RFC 1950 zlib compression (`ContentCompAlgo = 0`) or uncompressed blocks (`MksEncoder`, `encodeVobSubMks`, `encodeVobSubMksMulti`).
- **DVB-SUB (ETSI EN 300 743)**: `pes` (MPEG-2 Private Stream 1 `0x000001BD`), `dv` (`libbitsub` `"DV"` framing), and `raw` (`0x20 0x00 ... 0xFF` / `segmentsOnly` for `S_DVBSUB`) framing modes at 2-bit, 4-bit, or 8-bit CLUT depth, with automatic Display Definition Segments for non-PAL resolutions (`DvbEncoder`, `encodeDvb`, `encodeDvbRawPackets`).
- **Text, SRT, WebVTT, and Full ASS/SSA Rasterization**: pure-Rust shaping and rasterization (`harfrust` + `swash`/`zeno` + `fontdb` + `unicode-bidi` + `unicode-linebreak`) supporting styles, outlines, shadows, opaque boxes, `\blur`/`\be`, 2D/3D transforms, rect/vector `\clip`/`\iclip`, `\p` vector drawings, `\fad`/`\fade`, `\move`, `\t`, karaoke (`\k`/`\kf`/`\ko`), collision avoidance, and WebVTT cue settings/progressive reveal.
  - **Browser / WASM**: supply TTF/OTF/TTC font bytes via `engine.addFontData(bytes)` or the `fonts` option (pure ASS `\p` vector drawings render without any fonts).
  - **Native Rust**: also supports automatic OS font discovery via `engine.load_system_fonts()` (enabled by the default `system-fonts` Cargo feature).
- **Cross-Format Transcoding**: convert directly between PGS, VobSub, `.mks`, and DVB-SUB (`transcodeSubtitles` in TypeScript; `cues_from_pgs`, `cues_from_vobsub`, `cues_from_dvb` in Rust).
- **Optional Browser Web Worker Offloading**: pass `useWorker: true`, `onProgress`, and an `AbortSignal` (`signal`) to one-shot helpers—or manage a reusable `SubtitleEncoderWorker`—to keep heavy encoding off the main thread (falls back cleanly to main-thread async execution in Node/Bun/SSR).

### TypeScript (`libbitsub/encode`)

#### Encoding from bitmaps (RGBA or pre-indexed)

```ts
import { encodePgs, encodeVobSubMksMulti, encodeDvb } from 'libbitsub/encode'

const controller = new AbortController()

// Auto-quantized RGBA (Uint8Array, ImageData, HTMLCanvasElement, or OffscreenCanvas)
const supBytes = await encodePgs(
  [
    {
      startMs: 1000,
      endMs: 3500,
      regions: [{ x: 640, y: 900, width: 640, height: 80, rgba: rgbaBuffer }],
      fade: { fadeInMs: 250, fadeOutMs: 250 }
    }
  ],
  {
    screenWidth: 1920,
    screenHeight: 1080,
    frameRate: '23.976',
    useWorker: true,
    signal: controller.signal,
    onProgress: (p) => console.log(p.phase, p.completed, '/', p.total)
  }
)

// Pre-indexed lossless region + multi-track .mks (S_VOBSUB, zlib)
const mksBytes = await encodeVobSubMksMulti([
  {
    cues: [
      {
        startMs: 1000,
        endMs: 3000,
        regions: [{ x: 100, y: 380, width: 200, height: 40, indices, palette }]
      }
    ],
    options: { screenWidth: 720, screenHeight: 480, language: 'en' },
    trackName: 'English',
    languageBcp47: 'en-US',
    isDefault: true,
    compression: 'zlib'
  }
])

// DVB-SUB MPEG-2 PES (8-bit HD with auto-DDS)
const dvbPes = await encodeDvb(
  [{ startMs: 1000, endMs: 3000, regions: [{ x: 640, y: 900, width: 640, height: 80, rgba: rgbaBuffer }] }],
  { screenWidth: 1920, screenHeight: 1080, bitDepth: 8, framing: 'pes' }
)
```

#### Rendering SRT / WebVTT / ASS text into bitmap subtitles

```ts
import { encodeTextToPgs, encodeTextToVobSub, encodeTextToMks, encodeTextToDvb } from 'libbitsub/encode'

const fontBytes = new Uint8Array(await (await fetch('/fonts/DejaVuSans.ttf')).arrayBuffer())

const sup = await encodeTextToPgs(assOrSrtText, {
  format: 'ass', // optional; auto-detects SRT / WebVTT / ASS when omitted
  fonts: [fontBytes],
  pgs: { screenWidth: 1920, screenHeight: 1080, frameRate: '23.976' },
  useWorker: true
})

const vobsub = await encodeTextToVobSub(assOrSrtText, {
  fonts: [fontBytes],
  vobsub: { screenWidth: 720, screenHeight: 480, language: 'en' }
})
// vobsub.idx (string), vobsub.sub (Uint8Array), vobsub.palette (Uint8Array)

const mks = await encodeTextToMks(assOrSrtText, {
  fonts: [fontBytes],
  vobsub: { screenWidth: 720, screenHeight: 480, language: 'en' }
})

const dvb = await encodeTextToDvb(assOrSrtText, {
  fonts: [fontBytes],
  dvb: { screenWidth: 1920, screenHeight: 1080, bitDepth: 8, framing: 'pes' }
})
```

#### Cross-format transcoding

```ts
import { transcodeSubtitles } from 'libbitsub/encode'

const pgsBytes = await transcodeSubtitles({ format: 'mks', data: mksBytes }, 'pgs', { pgs: { frameRate: '23.976' } })
```

### Rust (`libbitsub-core`)

`libbitsub-core` enables `encode`, `text`, and `system-fonts` by default (use `default-features = false` for a minimal decode-only build, or `default-features = false, features = ["encode", "text"]` on `wasm32`). See [`crates/core/README.md`](./crates/core/README.md) for full Rust examples and Cargo feature details.

```rust
use libbitsub_core::encode::PgsEncodeOptions;
use libbitsub_core::text::{TextRenderOptions, TextSubtitleEngine, encode_text_to_pgs};

let mut engine = TextSubtitleEngine::new();
engine.load_system_fonts(); // or engine.add_font_data(ttf_bytes)

let sup = encode_text_to_pgs(
    &mut engine,
    srt_or_ass_text,
    None, // auto-detect SRT / WebVTT / ASS
    &TextRenderOptions::default(),
    PgsEncodeOptions::new(1920, 1080),
)?;
```

Full TypeScript encode API signatures are documented in [`references/api.md`](./references/api.md).

## GPU / present backends

libbitsub prefers:

1. WebGPU (main-thread present)
2. WebGL2 (main-thread present)
3. Worker OffscreenCanvas (decode + Canvas2D present off the UI thread)
4. Canvas2D (main-thread fallback for older TVs)

```ts
import { getRuntimeCapabilities, isWebGPUSupported } from 'libbitsub'

console.log({
  webgpu: isWebGPUSupported(),
  capabilities: getRuntimeCapabilities()
})
```

When Worker OffscreenCanvas is selected, composition/present moves into the shared worker —
using zero-copy WASM linear-memory `ImageData` views and a bounded per-surface LRU frame cache —
which reduces UI stalls during subtitle track switches, resizes, and display setting updates on constrained devices.
WebGPU and WebGL2 pool textures monotonically with half-texel inset UV clamping and hardware alpha premultiplication,
Canvas2D uses dirty-rect clearing with a grow-only scratch buffer, and Rust decoders tight-crop transparent margins directly from RLE/indexed planes before crossing the WASM boundary.

Use `onWebGPUFallback`, `onWebGL2Fallback`, `onEvent`, `onWarning`, or `getRuntimeCapabilities()`
to observe or explain the active backend path. Set `offscreenRender: false` to force main-thread
Canvas2D on the software tier.

## Compatibility & visual regression

A formal suite locks decoder edge cases and backend pixel parity:

- Malformed PGS / VobSub / MKS fixtures
- Palette edge cases and zero-length RLE runs
- Alternate display sizes (SD → 4K)
- Slow worker startup / shared init
- Pixel-level goldens across software, Canvas2D, WebGL2, and WebGPU

```bash
bun run test        # Rust core (includes compatibility fixtures)
bun run test:ts     # TypeScript fixtures, goldens, worker startup
bun run test:visual # Headless Chromium backend parity
bun run test:all    # All of the above
```

Browser/device support matrix (including webOS TV): [docs/COMPATIBILITY.md](./docs/COMPATIBILITY.md).

## Notes

- Worker mode is shared, but subtitle parser state is isolated per renderer session.
- Multiple subtitle renderers can coexist without reusing the same parser instance.
- If worker startup fails, the high-level API falls back to main-thread parsing and emits a `WORKER_FALLBACK` warning/event when diagnostics are being observed.
- The root decode entry point (`libbitsub`) handles bitmap subtitle playback only (PGS, VobSub, MKS, DVB-SUB). To create bitmap subtitles or rasterize SRT, WebVTT, and ASS/SSA text into PGS, VobSub, MKS, or DVB-SUB, use the optional `libbitsub/encode` subpath or the Rust `libbitsub-core` crate.

## API Reference

### Top-level exports

- `initWasm(): Promise<void>` initializes the WASM module. Called automatically by high-level renderers and on first import in browser environments. Safe to call multiple times. Only needed explicitly for low-level parser usage.
- `isWasmInitialized(): boolean` reports whether initialization has completed.
- `warmup(): Promise<void>` / `ready(): Promise<void>` pre-initialize the shared subtitle worker (including in-worker WASM). Safe to call multiple times; concurrent callers share one init promise. Prefer these in TV/player apps before the first track switch.
- `isWorkerAvailable(): boolean` / `isWorkerReady(): boolean` report worker support and whether the shared worker has finished initializing.
- `isWebGPUSupported(): boolean` checks WebGPU support.
- `detectSubtitleFormat(source: AutoSubtitleSource): 'pgs' | 'vobsub' | 'dvb' | null` detects the bitmap subtitle format from file hints or binary data.
- `createAutoSubtitleRenderer(options: AutoVideoSubtitleOptions): PgsRenderer | VobSubRenderer | DvbRenderer` creates a high-level renderer after format detection.
- `openSubtitles(source, options?): Promise<OpenedSubtitles>` initializes WASM, auto-detects the low-level format, and returns a normalized parser handle.
- `probeRangeSupport(url, options?)` / `fetchSubtitleAsset(url, options?, onChunk?)` / `fetchSubtitleText(url, options?)` perform Range-aware progressive asset downloads for custom loaders.
- `renderFrameData(frame, options?): SubtitleRenderedFrameData | null` composes a `SubtitleData` frame into exportable pixels.
- `toCanvas(frame, target?, options?): HTMLCanvasElement | OffscreenCanvas` draws a rendered frame to a new or existing canvas/context.
- `toImageBitmap(frame, options?): Promise<ImageBitmap>` creates an `ImageBitmap` from a subtitle frame export.
- `toBlob(frame, type?, quality?, options?): Promise<Blob>` encodes a subtitle frame export, defaulting to PNG.
- `SubtitleDiagnosticError` is the structured error class libbitsub uses for coded diagnostics.
- `createSubtitleDiagnosticError(...)` and `normalizeSubtitleError(...)` are exported for integrations that want to preserve libbitsub-style error codes.
- Legacy aliases remain exported: `PGSRenderer`, `VobsubRenderer`, `UnifiedSubtitleRenderer`.
- Optional integration entry points: `libbitsub/videojs`, `libbitsub/shaka`, `libbitsub/hlsjs`, `libbitsub/react`, `libbitsub/integrations` (see [examples/](./examples) and [references/api.md](./references/api.md)).

### High-level renderers

#### `PgsRenderer`

- `constructor(options: VideoSubtitleOptions)` creates a video-synced PGS renderer.
- `getDisplaySettings(): SubtitleDisplaySettings` returns the current layout settings.
- `setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void` updates layout settings.
- `resetDisplaySettings(): void` resets layout settings to defaults.
- `getStats(): SubtitleRendererStats` returns render statistics.
- `getCacheStats(): SubtitleCacheStats` returns cache occupancy, worker readiness, and session ID details.
- `getLastRenderInfo(): SubtitleLastRenderInfo | null` returns the last render attempt recorded in debug mode.
- `getMetadata(): SubtitleParserMetadata | null` returns track-level metadata.
- `getCurrentCueMetadata(): SubtitleCueMetadata | null` returns the currently displayed cue metadata.
- `getCueMetadata(index: number): SubtitleCueMetadata | null` returns metadata for a specific cue.
- `getCacheLimit(): number` returns the active frame-cache limit.
- `setCacheLimit(limit: number): void` updates the frame-cache limit.
- `setPrefetchWindow(window?: { before?: number; after?: number }): void` updates the prefetch window in-place.
- `setDebug(debug: boolean): void` toggles debug diagnostics in-place.
- `clearFrameCache(): void` clears the renderer-side and parser-side frame cache.
- `prefetchRange(startIndex: number, endIndex: number): Promise<void>` prefetches decoded frames for a cue range.
- `prefetchAroundTime(time: number, before?: number, after?: number): Promise<void>` prefetches around a playback time in seconds.
- `append(data: Uint8Array | ArrayBuffer): Promise<number>` pushes live bytes and returns newly indexed cues.
- `flush(): Promise<number>` finalizes trailing input and returns the total cue count.
- `reset(): Promise<void>` clears live parser, cue, cache, and presentation state for reuse.
- `dispose(): void` releases DOM, parser, and worker resources.

#### `VobSubRenderer`

- Supports the common `PgsRenderer` methods above, except `append()`, `flush()`, and `reset()`.
- `setDebandEnabled(enabled: boolean): void` enables or disables debanding.
- `setDebandThreshold(threshold: number): void` updates the deband threshold.
- `setDebandRange(range: number): void` updates the deband sample range.
- `debandEnabled: boolean` reports whether debanding is enabled.

#### `DvbRenderer`

- Supports all `PgsRenderer` methods above, including the live push API (no debanding).

### Low-level parsers

#### `PgsParser`

- `load(data: Uint8Array): number` loads PGS data and returns the cue count (simple in-memory path).
- `reset(): void` / `feed(data: Uint8Array): number` / `finishFeed(): number` progressive indexing APIs for streamed chunks.
- `pendingLen: number` incomplete trailing bytes retained between `feed()` calls.
- `getTimestamps(): Float64Array` returns cue timestamps in milliseconds.
- `count: number` returns the number of cues.
- `findIndexAtTimestamp(timeSeconds: number): number` finds the cue index for a playback time in seconds.
- `renderAtIndex(index: number): SubtitleData | undefined` renders a cue by index.
- `renderAtTimestamp(timeSeconds: number): SubtitleData | undefined` renders a cue at a playback time.
- `getMetadata(): SubtitleParserMetadata` returns parser metadata.
- `getCueMetadata(index: number, options?: SubtitleCueMetadataOptions): SubtitleCueMetadata | null` returns cue metadata (pass `{ includeBounds: false }` to skip pixel decoding on uncached cues).
- `getCueEndTime(index: number): number` returns the cue end time in milliseconds without decoding pixels.
- `clearCache(): void` clears parser-side caches.
- `dispose(): void` frees parser resources.

#### `DvbParser`

- Same progressive surface as `PgsParser` for `"DV"`-framed dumps and MPEG PES streams.
- `load(data: Uint8Array): number` / `feed` / `finishFeed` / `renderAtIndex` / `renderAtTimestamp` / `getMetadata` / `getCueMetadata` / `dispose`.
- `getEndTimestamps(): Float64Array` returns the page-timeout-aware cue end timestamps in milliseconds.

#### `VobSubParserLowLevel`

- `loadFromData(idxContent: string, subData: Uint8Array): void` loads IDX and SUB data (simple in-memory path).
- `loadFromIdx(idxContent: string): void` indexes timestamps and `.sub` file positions from IDX before packet bytes arrive.
- `attachSubData(subData: Uint8Array): void` attaches full `.sub` packets after an IDX-first load.
- `getCueFilePositions(): Float64Array` / `setSubTotalSize(totalBytes: number): void` / `addSubRange(startOffset: number, data: Uint8Array): void` / `hasSubRangeForCue(index: number): boolean` support sparse on-demand `.sub` range loading.
- `hasSubData: boolean` whether packet bytes are currently attached.
- `loadFromSubOnly(subData: Uint8Array): void` loads SUB-only VobSub data.
- `getTimestamps(): Float64Array`, `count`, `findIndexAtTimestamp()`, `renderAtIndex()`, `renderAtTimestamp()`, `getMetadata()`, `getCueMetadata()`, `clearCache()`, and `dispose()` behave like `PgsParser`.
- `setDebandEnabled(enabled: boolean): void`, `setDebandThreshold(threshold: number): void`, `setDebandRange(range: number): void`, and `debandEnabled` control debanding.

#### `UnifiedSubtitleParser`

- `loadPgs(data: Uint8Array): number` loads PGS data.
- `loadVobSub(idxContent: string, subData: Uint8Array): void` loads VobSub from IDX and SUB.
- `loadVobSubOnly(subData: Uint8Array): void` loads SUB-only VobSub data.
- `loadDvb(data: Uint8Array): number` loads DVB data.
- `loadAuto(source: AutoSubtitleSource): SubtitleFormatName` detects and loads a supported bitmap subtitle format.
- `format: 'pgs' | 'vobsub' | 'dvb' | null` returns the active format.
- `getTimestamps()`, `count`, `findIndexAtTimestamp()`, `renderAtIndex()`, `renderAtTimestamp()`, `getMetadata()`, `getCueMetadata()`, `clearCache()`, and `dispose()` are available as on the format-specific parsers.

### Core option and data types

#### `VideoSubtitleOptions`

```ts
interface VideoSubtitleOptions {
  video: HTMLVideoElement
  container?: HTMLElement | ShadowRoot
  canvas?: HTMLCanvasElement
  devicePixelRatioCap?: number
  backend?: 'auto' | 'webgpu' | 'webgl2' | 'worker-offscreen' | 'canvas2d'
  subUrl?: string
  subContent?: ArrayBuffer
  workerUrl?: string
  onLoading?: () => void
  onLoaded?: () => void
  onError?: (error: Error) => void
  onWebGPUFallback?: () => void
  onWebGL2Fallback?: () => void
  offscreenRender?: boolean // default true — Worker OffscreenCanvas on Canvas2D tier
  frameAwareSync?: boolean // default true — sync to presented-frame mediaTime when available
  displaySettings?: Partial<SubtitleDisplaySettings>
  cacheLimit?: number
  prefetchWindow?: {
    before?: number
    after?: number
  }
  streamingLoad?: boolean // default true — progressive URL loads
  rangeRequests?: boolean // default true — use HTTP Range when supported
  maxSubtitleBytes?: number // default 256 MiB — larger downloads are rejected
  onEvent?: (event: SubtitleRendererEvent) => void
}
```

#### `VideoVobSubOptions`

```ts
interface VideoVobSubOptions extends VideoSubtitleOptions {
  idxUrl?: string
  idxContent?: string
}
```

#### `AutoVideoSubtitleOptions`

```ts
interface AutoVideoSubtitleOptions extends Omit<VideoVobSubOptions, 'subUrl' | 'idxUrl'> {
  subUrl?: string
  idxUrl?: string
  fileName?: string
}
```

#### `SubtitleDisplaySettings`

```ts
interface SubtitleDisplaySettings {
  scale: number
  aspectMode: 'stretch' | 'contain' | 'cover'
  verticalOffset: number
  horizontalOffset: number
  horizontalAlign: 'left' | 'center' | 'right'
  bottomPadding: number
  safeArea: number
  opacity: number
}
```

#### `SubtitleRendererEvent`

```ts
type SubtitleRendererEvent =
  | { type: 'loading'; format: SubtitleFormatName }
  | { type: 'loaded'; format: SubtitleFormatName; metadata: SubtitleParserMetadata }
  | { type: 'error'; format: SubtitleFormatName; error: SubtitleDiagnosticErrorLike }
  | { type: 'warning'; warning: SubtitleDiagnosticWarning }
  | { type: 'renderer-change'; renderer: 'webgpu' | 'webgl2' | 'worker-offscreen' | 'canvas2d' }
  | { type: 'worker-state'; enabled: boolean; ready: boolean; sessionId: string | null; fallback?: boolean }
  | { type: 'cache-change'; cachedFrames: number; pendingRenders: number; cacheLimit: number }
  | { type: 'cue-change'; cue: SubtitleCueMetadata | null }
  | { type: 'stats'; stats: SubtitleRendererStatsSnapshot }
```

#### `SubtitleRendererStats` and `SubtitleRendererStatsSnapshot`

Both shapes expose:

- `framesRendered`
- `framesDropped`
- `avgRenderTime`
- `maxRenderTime`
- `minRenderTime`
- `lastRenderTime`
- `renderFps`
- `usingWorker`
- `cachedFrames`
- `pendingRenders`
- `totalEntries`
- `currentIndex`
- `syncMode`

Related diagnostics shapes:

- `SubtitleCacheStats` from `getCacheStats()`.
- `SubtitleLastRenderInfo` from `getLastRenderInfo()` when `debug` is enabled.

#### `SubtitleParserMetadata`

```ts
interface SubtitleParserMetadata {
  format: 'pgs' | 'vobsub' | 'dvb'
  cueCount: number
  screenWidth: number
  screenHeight: number
  language?: string | null
  trackId?: string | null
  hasIdxMetadata?: boolean
}
```

#### `SubtitleCueMetadata`

```ts
interface SubtitleCueMetadata {
  index: number
  format: 'pgs' | 'vobsub' | 'dvb'
  startTime: number
  endTime: number
  duration: number
  screenWidth: number
  screenHeight: number
  bounds: SubtitleCueBounds | null
  compositionCount: number
  paletteId?: number
  compositionState?: number
  language?: string | null
  trackId?: string | null
  filePosition?: number
}
```

#### `AutoSubtitleSource`

```ts
interface AutoSubtitleSource {
  data?: ArrayBuffer | Uint8Array
  subData?: ArrayBuffer | Uint8Array
  idxContent?: string
  fileName?: string
  subUrl?: string
  idxUrl?: string
}
```

#### `SubtitleData`

```ts
interface SubtitleData {
  width: number
  height: number
  compositionData: SubtitleCompositionData[]
}

interface SubtitleCompositionData {
  pixelData: ImageData
  x: number
  y: number
}
```

## License

MIT
