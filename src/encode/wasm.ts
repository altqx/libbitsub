/**
 * Modern-only WASM loader for `libbitsub/encode` (`pkg-encode/libbitsub_encode`).
 *
 * Supports Browser (`fetch` / streaming instantiate), Bun, and Node (`file://` disk read fallback).
 */

export type EncodeWasmModule = typeof import('../../pkg-encode/libbitsub_encode')

let encodeWasmModule: EncodeWasmModule | null = null
let encodeWasmInitPromise: Promise<void> | null = null
let compiledEncodeWasmModule: WebAssembly.Module | null = null

/**
 * Return the cached compiled `WebAssembly.Module` for `libbitsub_encode_bg.wasm`, if available.
 * Used by `SubtitleEncoderWorker` to skip re-fetching and re-compiling the 1.83 MiB binary.
 */
export function getCompiledEncodeWasmModule(): WebAssembly.Module | null {
  return compiledEncodeWasmModule
}

/**
 * Cache a compiled `WebAssembly.Module` (e.g. returned from an initialized encode worker)
 * so subsequent worker spawns or `AbortSignal` respawns instantiate directly from it.
 */
export function setCompiledEncodeWasmModule(module: WebAssembly.Module): void {
  compiledEncodeWasmModule = module
}

function getPublicFallbackUrl(fileName: string): string {
  const path = `/libbitsub/encode/${fileName}`
  if (typeof window !== 'undefined') {
    return new URL(path, window.location.origin).href
  }
  return path
}

/** Get the resolved URL of `libbitsub_encode_bg.wasm`. */
export function getEncodeWasmUrl(): string {
  try {
    return new URL('../../pkg-encode/libbitsub_encode_bg.wasm', import.meta.url).href
  } catch {
    return getPublicFallbackUrl('libbitsub_encode_bg.wasm')
  }
}

/** Get the resolved URL of `libbitsub_encode.js` glue script. */
export function getEncodeWasmGlueUrl(): string {
  try {
    return new URL('../../pkg-encode/libbitsub_encode.js', import.meta.url).href
  } catch {
    return getPublicFallbackUrl('libbitsub_encode.js')
  }
}

interface BunGlobal {
  file?: (path: URL) => { arrayBuffer(): Promise<ArrayBuffer> }
}

async function readLocalFileBytes(url: URL): Promise<Uint8Array<ArrayBuffer>> {
  const bun = (globalThis as { Bun?: BunGlobal }).Bun
  if (bun && typeof bun.file === 'function') {
    return new Uint8Array(await bun.file(url).arrayBuffer())
  }
  const fsSpecifier = 'node:fs/promises'
  const fs = (await import(/* @vite-ignore */ fsSpecifier)) as {
    readFile(path: URL): Promise<Uint8Array>
  }
  const buf = await fs.readFile(url)
  const copy = new Uint8Array(buf.byteLength)
  copy.set(buf)
  return copy
}

async function compileWasmFromUrl(url: URL): Promise<WebAssembly.Module> {
  if (url.protocol === 'file:') {
    const bytes = await readLocalFileBytes(url)
    return await WebAssembly.compile(bytes)
  }

  const response = await fetch(url)
  if (!response.ok) {
    throw new Error(`Failed to fetch encode WASM (${response.status} ${response.statusText}): ${url.href}`)
  }

  if (typeof WebAssembly.compileStreaming === 'function') {
    try {
      return await WebAssembly.compileStreaming(response.clone())
    } catch {
      // Fallback for servers missing `application/wasm` Content-Type
    }
  }

  const bytes = await response.arrayBuffer()
  return await WebAssembly.compile(bytes)
}

/**
 * Initialize the modern `libbitsub/encode` WASM module.
 * Safe to call multiple times; subsequent calls reuse the initialized module.
 *
 * Also caches the compiled `WebAssembly.Module` so `SubtitleEncoderWorker` can instantiate
 * without re-fetching or re-compiling the WASM binary.
 *
 * @param wasmSource Optional custom URL, `Uint8Array`, `ArrayBuffer`, or precompiled `WebAssembly.Module`.
 */
export async function initEncodeWasm(
  wasmSource?: string | URL | Uint8Array | ArrayBuffer | WebAssembly.Module
): Promise<void> {
  if (encodeWasmModule) return
  if (encodeWasmInitPromise) return encodeWasmInitPromise

  const pending = (async () => {
    const mod = await import('../../pkg-encode/libbitsub_encode')

    if (wasmSource instanceof WebAssembly.Module) {
      compiledEncodeWasmModule = wasmSource
      await mod.default({ module_or_path: wasmSource })
      encodeWasmModule = mod
      return
    }

    if (wasmSource instanceof Uint8Array || wasmSource instanceof ArrayBuffer) {
      const bytes =
        wasmSource instanceof ArrayBuffer
          ? wasmSource
          : wasmSource.byteOffset === 0 && wasmSource.byteLength === wasmSource.buffer.byteLength
            ? (wasmSource.buffer as ArrayBuffer)
            : wasmSource.slice().buffer
      const compiled = await WebAssembly.compile(bytes)
      compiledEncodeWasmModule = compiled
      await mod.default({ module_or_path: compiled })
      encodeWasmModule = mod
      return
    }

    const resolvedUrl =
      wasmSource instanceof URL
        ? wasmSource
        : typeof wasmSource === 'string'
          ? new URL(wasmSource, import.meta.url)
          : new URL('../../pkg-encode/libbitsub_encode_bg.wasm', import.meta.url)

    const compiled =
      !wasmSource && compiledEncodeWasmModule
        ? compiledEncodeWasmModule
        : await compileWasmFromUrl(resolvedUrl)

    if (!wasmSource) {
      compiledEncodeWasmModule = compiled
    } else if (!compiledEncodeWasmModule) {
      compiledEncodeWasmModule = compiled
    }

    await mod.default({ module_or_path: compiled })
    encodeWasmModule = mod
  })()

  encodeWasmInitPromise = pending
  try {
    await pending
  } catch (error) {
    if (encodeWasmInitPromise === pending) {
      encodeWasmInitPromise = null
    }
    throw error
  }
}

/** Check whether the `libbitsub/encode` WASM module has been initialized. */
export function isEncodeWasmInitialized(): boolean {
  return encodeWasmModule !== null
}

/** Return the initialized `libbitsub/encode` WASM module, throwing if not initialized. */
export function getEncodeWasm(): EncodeWasmModule {
  if (!encodeWasmModule) {
    throw new Error('Encode WASM module not initialized. Call initEncodeWasm() first.')
  }
  return encodeWasmModule
}
