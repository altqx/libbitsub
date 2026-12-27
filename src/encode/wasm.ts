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

export function setCompiledEncodeWasmModule(module: WebAssembly.Module): void {
  compiledEncodeWasmModule = module
}

function getRuntimeLocation(): { href?: string; origin?: string } | undefined {
  if (typeof globalThis.location === 'object' && globalThis.location !== null) {
    return globalThis.location
  }
  if (typeof window !== 'undefined' && typeof window.location === 'object' && window.location !== null) {
    return window.location
  }
  return undefined
}

function getPublicFallbackUrl(fileName: string): string {
  const path = `/libbitsub/encode/${fileName}`
  const origin = getRuntimeLocation()?.origin
  if (typeof origin === 'string' && origin !== 'null') {
    try {
      return new URL(path, origin).href
    } catch {}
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

function resolveWasmUrl(wasmSource: string | URL | undefined): URL | string {
  if (wasmSource instanceof URL) {
    return wasmSource
  }
  if (typeof wasmSource === 'string') {
    try {
      return new URL(wasmSource)
    } catch {}
    const loc = getRuntimeLocation()
    if (typeof loc?.href === 'string') {
      try {
        return new URL(wasmSource, loc.href)
      } catch {}
    }
    if (typeof loc?.origin === 'string' && loc.origin !== 'null') {
      try {
        return new URL(wasmSource, loc.origin)
      } catch {}
    }
    try {
      return new URL(wasmSource, import.meta.url)
    } catch {}
    return wasmSource
  }
  const defaultUrl = getEncodeWasmUrl()
  try {
    return new URL(defaultUrl)
  } catch {
    return defaultUrl
  }
}

async function compileWasmFromUrl(url: URL | string): Promise<WebAssembly.Module> {
  if (url instanceof URL && url.protocol === 'file:') {
    const bytes = await readLocalFileBytes(url)
    return await WebAssembly.compile(bytes)
  }

  const response = await fetch(url)
  if (!response.ok) {
    const label = url instanceof URL ? url.href : url
    throw new Error(`Failed to fetch encode WASM (${response.status} ${response.statusText}): ${label}`)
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
      await mod.default({ module_or_path: wasmSource })
      compiledEncodeWasmModule = wasmSource
      encodeWasmModule = mod
      return
    }

    if (wasmSource instanceof Uint8Array || wasmSource instanceof ArrayBuffer) {
      const bytes: BufferSource =
        wasmSource instanceof ArrayBuffer
          ? wasmSource
          : wasmSource.buffer instanceof ArrayBuffer
            ? (wasmSource as Uint8Array<ArrayBuffer>)
            : wasmSource.slice()
      const compiled = await WebAssembly.compile(bytes)
      await mod.default({ module_or_path: compiled })
      compiledEncodeWasmModule = compiled
      encodeWasmModule = mod
      return
    }

    const compiled =
      !wasmSource && compiledEncodeWasmModule
        ? compiledEncodeWasmModule
        : await compileWasmFromUrl(resolveWasmUrl(wasmSource))

    await mod.default({ module_or_path: compiled })
    if (!wasmSource || !compiledEncodeWasmModule) {
      compiledEncodeWasmModule = compiled
    }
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
