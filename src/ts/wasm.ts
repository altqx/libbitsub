type WasmModule = typeof import('../../pkg/libbitsub')

/** Which WASM build is used by the current engine. */
export type WasmVariant = 'modern' | 'compat'

let wasmModule: WasmModule | null = null
let wasmInitPromise: Promise<void> | null = null
let wasmVariant: WasmVariant | null = null

// (module (func (result i32 i32) i32.const 0 i32.const 0))
const MULTI_VALUE_PROBE = new Uint8Array([
  0, 97, 115, 109, 1, 0, 0, 0, 1, 6, 1, 96, 0, 2, 127, 127, 3, 2, 1, 0, 10, 8, 1, 6, 0, 65, 0, 65, 0, 11
])

// (module (func (drop (ref.null extern))))
const REFERENCE_TYPES_PROBE = new Uint8Array([
  0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 7, 1, 5, 0, 208, 111, 26, 11
])

// (module (func (drop (v128.const i32x4 0 0 0 0))))
const SIMD128_PROBE = new Uint8Array([
  0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 23, 1, 21, 0, 253, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 26, 11
])

function detectWasmVariant(): WasmVariant {
  try {
    if (
      WebAssembly.validate(MULTI_VALUE_PROBE) &&
      WebAssembly.validate(REFERENCE_TYPES_PROBE) &&
      WebAssembly.validate(SIMD128_PROBE)
    ) {
      return 'modern'
    }
  } catch {}
  return 'compat'
}

/** Get the WASM build selected for the current engine. */
export function getWasmVariant(): WasmVariant {
  wasmVariant ??= detectWasmVariant()
  return wasmVariant
}

/**
 * Initialize the WASM module. Must be called before using any rendering functions.
 * Can be called early to pre-load the WASM module before it's needed.
 */
export async function initWasm(): Promise<void> {
  if (wasmModule) return
  if (wasmInitPromise) return wasmInitPromise

  const pending = (async () => {
    const mod =
      getWasmVariant() === 'modern'
        ? await import('../../pkg/libbitsub')
        : ((await import('../../pkg-compat/libbitsub')) as unknown as WasmModule)
    await mod.default()
    wasmModule = mod
  })()

  wasmInitPromise = pending
  try {
    await pending
  } finally {
    if (wasmInitPromise === pending) {
      wasmInitPromise = null
    }
  }
}

/** Check if WASM is initialized. */
export function isWasmInitialized(): boolean {
  return wasmModule !== null
}

export function getWasm(): WasmModule {
  if (!wasmModule) {
    throw new Error('WASM module not initialized. Call initWasm() first.')
  }
  return wasmModule
}

function getPublicFallbackUrl(fileName: string): string {
  const path = getWasmVariant() === 'modern' ? `/libbitsub/${fileName}` : `/libbitsub/compat/${fileName}`
  if (typeof window !== 'undefined' && window.location) {
    const origin = window.location.origin
    if (typeof origin === 'string' && origin.length > 0 && origin !== 'null') {
      try {
        return new URL(path, origin).href
      } catch {}
    }
    const href = window.location.href
    if (typeof href === 'string' && href.length > 0) {
      try {
        return new URL(path, href).href
      } catch {}
    }
  }

  return path
}

// The `new URL('<literal>', import.meta.url)` calls stay literal so bundlers emit both builds as assets.

export function getWasmUrl(): string {
  try {
    return getWasmVariant() === 'modern'
      ? new URL('../../pkg/libbitsub_bg.wasm', import.meta.url).href
      : new URL('../../pkg-compat/libbitsub_bg.wasm', import.meta.url).href
  } catch {
    return getPublicFallbackUrl('libbitsub_bg.wasm')
  }
}

export function getWasmGlueUrl(): string {
  try {
    return getWasmVariant() === 'modern'
      ? new URL('../../pkg/libbitsub.js', import.meta.url).href
      : new URL('../../pkg-compat/libbitsub.js', import.meta.url).href
  } catch {
    return getPublicFallbackUrl('libbitsub.js')
  }
}

export function getWasmClassicGlueUrl(): string {
  try {
    return getWasmVariant() === 'modern'
      ? new URL('../../pkg/libbitsub.classic.js', import.meta.url).href
      : new URL('../../pkg-compat/libbitsub.classic.js', import.meta.url).href
  } catch {
    return getPublicFallbackUrl('libbitsub.classic.js')
  }
}

export function resetWasmForTests(): void {
  wasmModule = null
  wasmInitPromise = null
  wasmVariant = null
}

if (typeof window !== 'undefined') {
  setTimeout(() => {
    initWasm().catch((err) => console.warn('[libbitsub] WASM pre-init failed:', err))
  }, 100)
}
