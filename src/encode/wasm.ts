/**
 * Modern-only WASM loader for `libbitsub/encode` (`pkg-encode/libbitsub_encode`).
 *
 * Supports Browser (`fetch` / streaming instantiate), Bun, and Node (`file://` disk read fallback).
 */

export type EncodeWasmModule = typeof import('../../pkg-encode/libbitsub_encode')

let encodeWasmModule: EncodeWasmModule | null = null
let encodeWasmInitPromise: Promise<void> | null = null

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

async function readLocalFileBytes(url: URL): Promise<Uint8Array> {
  const bun = (globalThis as { Bun?: BunGlobal }).Bun
  if (bun && typeof bun.file === 'function') {
    return new Uint8Array(await bun.file(url).arrayBuffer())
  }
  const fsSpecifier = 'node:fs/promises'
  const fs = (await import(/* @vite-ignore */ fsSpecifier)) as {
    readFile(path: URL): Promise<Uint8Array>
  }
  const buf = await fs.readFile(url)
  return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength)
}

/**
 * Initialize the modern `libbitsub/encode` WASM module.
 * Safe to call multiple times; subsequent calls reuse the initialized module.
 *
 * @param wasmSource Optional custom URL, `Uint8Array`, or `ArrayBuffer` for `libbitsub_encode_bg.wasm`.
 */
export async function initEncodeWasm(wasmSource?: string | URL | Uint8Array | ArrayBuffer): Promise<void> {
  if (encodeWasmModule) return
  if (encodeWasmInitPromise) return encodeWasmInitPromise

  const pending = (async () => {
    const mod = await import('../../pkg-encode/libbitsub_encode')

    if (wasmSource instanceof Uint8Array || wasmSource instanceof ArrayBuffer) {
      const bytes = wasmSource instanceof Uint8Array ? wasmSource : new Uint8Array(wasmSource)
      await mod.default({ module_or_path: bytes })
      encodeWasmModule = mod
      return
    }

    const resolvedUrl =
      wasmSource instanceof URL
        ? wasmSource
        : typeof wasmSource === 'string'
          ? new URL(wasmSource, import.meta.url)
          : new URL('../../pkg-encode/libbitsub_encode_bg.wasm', import.meta.url)

    if (resolvedUrl.protocol === 'file:') {
      const bytes = await readLocalFileBytes(resolvedUrl)
      await mod.default({ module_or_path: bytes })
    } else {
      await mod.default({ module_or_path: resolvedUrl })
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
