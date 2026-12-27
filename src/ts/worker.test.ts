import { afterAll, beforeAll, beforeEach, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'

import { saveGlobals } from './test-harness'
import {
  createWorkerScript,
  getOrCreateWorker,
  isWorkerReady,
  ready,
  resetWorkerForTests,
  sendToWorker,
  warmup
} from './worker'

class MockWorker {
  static response: { type: 'initComplete'; success: true } | { type: 'error'; message: string } = {
    type: 'initComplete',
    success: true
  }
  static requestResponse: { type: 'error'; message: string } | { type: 'cacheCleared'; sessionId: string } | null = null
  static failWithNativeError = false
  static rejectModuleOption = false
  static failModuleWorkerWithSyntaxError = false
  static instances: MockWorker[] = []
  static initMessages: { type: string; wasmUrl?: string; glueUrl?: string }[] = []
  static constructorOptions: unknown[] = []
  readonly isModule: boolean
  terminated = false

  onmessage: ((event: MessageEvent) => void) | null = null
  onerror: ((event: ErrorEvent) => void) | null = null

  constructor(_url: unknown, options?: { type?: string }) {
    MockWorker.constructorOptions.push(options)
    this.isModule = options?.type === 'module'
    if (MockWorker.rejectModuleOption && this.isModule) {
      throw new TypeError('Module scripts are not supported on DedicatedWorker yet')
    }
    MockWorker.instances.push(this)
  }

  postMessage(message: { _id: number; type: string; wasmUrl?: string; glueUrl?: string }): void {
    if (message.type === 'init') {
      MockWorker.initMessages.push({
        type: message.type,
        wasmUrl: message.wasmUrl,
        glueUrl: message.glueUrl
      })
    }
    setTimeout(() => {
      if (MockWorker.failModuleWorkerWithSyntaxError && this.isModule) {
        this.onerror?.(new ErrorEvent('error', { message: 'Uncaught SyntaxError: Unexpected token import' }))
        return
      }
      if (MockWorker.failWithNativeError) {
        this.onerror?.(new ErrorEvent('error', { message: 'Worker crashed' }))
        return
      }
      const response = message.type === 'init' ? MockWorker.response : MockWorker.requestResponse
      if (response) this.onmessage?.({ data: { _id: message._id, ...response } } as MessageEvent)
    }, 10)
  }

  terminate(): void {
    this.terminated = true
  }
}

let restoreGlobals: (() => void) | undefined

beforeAll(() => {
  restoreGlobals = saveGlobals(['Worker', 'window'])
  Object.defineProperty(globalThis, 'Worker', {
    configurable: true,
    writable: true,
    enumerable: true,
    value: MockWorker
  })
  if (typeof globalThis.window === 'undefined') {
    Object.defineProperty(globalThis, 'window', {
      configurable: true,
      writable: true,
      enumerable: true,
      value: globalThis
    })
  }
})

beforeEach(() => {
  resetWorkerForTests()
  MockWorker.response = { type: 'initComplete', success: true }
  MockWorker.requestResponse = null
  MockWorker.failWithNativeError = false
  MockWorker.rejectModuleOption = false
  MockWorker.failModuleWorkerWithSyntaxError = false
  MockWorker.instances = []
  MockWorker.initMessages = []
  MockWorker.constructorOptions = []
})

afterAll(() => {
  resetWorkerForTests()
  restoreGlobals?.()
})

test('rejects an initialization error from the worker', async () => {
  MockWorker.response = { type: 'error', message: 'WASM glue failed to load' }

  await expect(getOrCreateWorker()).rejects.toThrow('WASM glue failed to load')
})

test('recovers from a native initialization error', async () => {
  MockWorker.failWithNativeError = true
  MockWorker.response = { type: 'initComplete', success: true }

  await expect(getOrCreateWorker()).rejects.toThrow('Worker crashed')
  expect(MockWorker.instances.at(-1)?.terminated).toBe(true)
  expect(isWorkerReady()).toBe(false)

  MockWorker.failWithNativeError = false
  await expect(getOrCreateWorker()).resolves.toBeInstanceOf(MockWorker)
  expect(isWorkerReady()).toBe(true)
})

test('waits for an in-flight worker WASM initialization before sending requests', async () => {
  expect(isWorkerReady()).toBe(false)
  MockWorker.requestResponse = { type: 'cacheCleared', sessionId: 'init-wait' }

  const first = getOrCreateWorker()
  const second = getOrCreateWorker()

  expect(second).toBe(first)
  expect(isWorkerReady()).toBe(false)
  await expect(sendToWorker({ type: 'clearPgsCache', sessionId: 'init-wait' })).rejects.toThrow(
    'Worker not initialized'
  )

  expect(await second).toBe(await first)
  expect(isWorkerReady()).toBe(true)
  expect(await sendToWorker({ type: 'clearPgsCache', sessionId: 'init-wait' })).toEqual({
    type: 'cacheCleared',
    sessionId: 'init-wait'
  })
  expect(MockWorker.initMessages).toHaveLength(1)
})

test('warmup and ready share a single worker-init promise', async () => {
  expect(isWorkerReady()).toBe(false)

  const [warm, wait, viaGet] = await Promise.all([warmup(), ready(), getOrCreateWorker()])

  expect(warm).toBeUndefined()
  expect(wait).toBeUndefined()
  expect(viaGet).toBeInstanceOf(MockWorker)
  expect(isWorkerReady()).toBe(true)
  await expect(ready()).resolves.toBeUndefined()
  expect(MockWorker.initMessages).toHaveLength(1)
  expect(MockWorker.instances).toHaveLength(1)
})

test('does not publish the shared worker when WASM init fails', async () => {
  MockWorker.response = { type: 'error', message: 'import failed' }
  expect(isWorkerReady()).toBe(false)

  await expect(warmup()).rejects.toThrow('import failed')
  expect(isWorkerReady()).toBe(false)
  expect(MockWorker.instances.at(-1)?.terminated).toBe(true)

  MockWorker.response = { type: 'initComplete', success: true }
  await warmup()
  expect(isWorkerReady()).toBe(true)
})

test('returns ordinary worker errors to renderer callers', async () => {
  await getOrCreateWorker()
  MockWorker.requestResponse = { type: 'error', message: 'Failed to render frame' }

  await expect(sendToWorker({ type: 'clearPgsCache', sessionId: 'test-session' })).resolves.toEqual({
    type: 'error',
    message: 'Failed to render frame'
  })
})

test('sends the wasm and glue URLs to the worker during initialization', async () => {
  await getOrCreateWorker()

  const initMessage = MockWorker.initMessages.at(-1)
  expect(initMessage?.type).toBe('init')
  expect(initMessage?.wasmUrl).toContain('libbitsub_bg.wasm')
  expect(typeof initMessage?.glueUrl).toBe('string')
  expect(initMessage?.glueUrl).toContain('libbitsub')
  expect(initMessage?.glueUrl?.endsWith('.js')).toBe(true)
})

test('rejects pending work and recovers after a native worker error', async () => {
  await getOrCreateWorker()
  const worker = MockWorker.instances.at(-1)!
  const pendingRequest = sendToWorker({ type: 'clearPgsCache', sessionId: 'test-session' })

  worker.onerror?.(new ErrorEvent('error', { message: 'Worker crashed' }))

  await expect(pendingRequest).rejects.toThrow('Worker crashed')
  expect(worker.terminated).toBe(true)

  await expect(getOrCreateWorker()).resolves.toBeInstanceOf(MockWorker)
})

test('falls back to a classic worker with classic glue when module workers throw', async () => {
  MockWorker.rejectModuleOption = true

  const worker = await getOrCreateWorker()
  expect(worker).toBeInstanceOf(MockWorker)
  expect(isWorkerReady()).toBe(true)
  expect(MockWorker.constructorOptions).toEqual([{ type: 'module' }, undefined])
  expect(MockWorker.initMessages).toHaveLength(1)
  expect(MockWorker.initMessages[0]?.glueUrl).toEndWith('.classic.js')

  // After a subsequent crash, restart skips module mode directly.
  const current = MockWorker.instances.at(-1)!
  current.onerror?.(new ErrorEvent('error', { message: 'Worker crashed' }))
  expect(isWorkerReady()).toBe(false)

  await getOrCreateWorker()
  expect(MockWorker.constructorOptions).toEqual([{ type: 'module' }, undefined, undefined])
})

test('falls back to a classic worker when module option is ignored and script syntax fails (Chromium 57-67)', async () => {
  MockWorker.failModuleWorkerWithSyntaxError = true

  const worker = await getOrCreateWorker()
  expect(worker).toBeInstanceOf(MockWorker)
  expect(isWorkerReady()).toBe(true)
  expect(MockWorker.instances).toHaveLength(2)
  expect(MockWorker.instances[0]?.terminated).toBe(true)
  expect(MockWorker.instances[1]?.isModule).toBe(false)
  expect(MockWorker.initMessages.at(-1)?.glueUrl).toEndWith('.classic.js')
})

test('classic worker script loads pkg-compat classic glue via importScripts and decodes PGS and VobSub', async () => {
  const pkgRoot = new URL('../../', import.meta.url)
  const classicGlueSrc = readFileSync(new URL('pkg-compat/libbitsub.classic.js', pkgRoot), 'utf8')
  const compatWasmBytes = readFileSync(new URL('pkg-compat/libbitsub_bg.wasm', pkgRoot))
  const vobIdx = readFileSync(new URL('src/testfiles/vobsub.idx', pkgRoot), 'utf8')
  const vobSub = readFileSync(new URL('src/testfiles/vobsub.sub', pkgRoot))

  const script = createWorkerScript('classic')
  const posted: Array<{ msg: Record<string, unknown>; argCount: number }> = []
  const importedUrls: string[] = []
  const selfObj: Record<string, unknown> = {
    postMessage(...args: unknown[]) {
      posted.push({ msg: args[0] as Record<string, unknown>, argCount: args.length })
    }
  }

  const fakeFetch = async () =>
    new Response(compatWasmBytes, {
      status: 200,
      headers: { 'content-type': 'application/wasm' }
    })

  const importScriptsFn = (url: string) => {
    importedUrls.push(url)
    const bindgen = new Function('fetch', `${classicGlueSrc}\nreturn wasm_bindgen;`)(fakeFetch)
    selfObj.wasm_bindgen = bindgen
  }

  const factory = new Function('self', 'importScripts', 'fetch', script)
  factory(selfObj, importScriptsFn, fakeFetch)

  const onmessage = selfObj.onmessage as (event: { data: Record<string, unknown> }) => Promise<void>
  let nextId = 1
  const send = async (request: Record<string, unknown>) => {
    const id = nextId++
    const before = posted.length
    await onmessage({ data: { _id: id, ...request } })
    const entry = posted.slice(before).find((item) => item.msg._id === id)
    if (!entry) throw new Error(`No response for ${String(request.type)}`)
    return entry
  }

  const initRes = await send({
    type: 'init',
    wasmUrl: 'https://example.test/pkg-compat/libbitsub_bg.wasm',
    glueUrl: 'https://example.test/pkg-compat/libbitsub.classic.js'
  })
  expect(initRes.msg).toEqual({ _id: 1, type: 'initComplete', success: true })
  expect(initRes.argCount).toBe(1)
  expect(importedUrls).toEqual(['https://example.test/pkg-compat/libbitsub.classic.js'])

  const pgsBytes = new Uint8Array([
    0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x16, 0x00, 0x13, 0x07, 0x80, 0x04, 0x38, 0x10, 0x00,
    0x00, 0x80, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x20, 0x50, 0x47, 0x00, 0x01, 0x5f, 0x90,
    0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x10, 0x80, 0x80, 0x00, 0x01, 0xeb, 0x80, 0x80, 0xff,
    0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00, 0x13, 0x00, 0x01, 0x00, 0xc0, 0x00, 0x00,
    0x0c, 0x00, 0x04, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x50, 0x47, 0x00, 0x01, 0x5f, 0x90,
    0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00
  ])
  const loadPgs = await send({ type: 'loadPgs', sessionId: 'pgs-1', data: pgsBytes.buffer })
  expect(loadPgs.msg.type).toBe('pgsLoaded')
  expect(loadPgs.msg.count).toBe(1)

  const renderPgs = await send({ type: 'renderPgsAtIndex', sessionId: 'pgs-1', index: 0 })
  expect(renderPgs.msg.type).toBe('pgsFrame')
  expect((renderPgs.msg.frame as { compositions: unknown[] }).compositions).toHaveLength(1)

  const clearPgs = await send({ type: 'clearPgsCache', sessionId: 'pgs-1' })
  expect(clearPgs.msg.type).toBe('cleared')

  const subCopy = new Uint8Array(vobSub.byteLength)
  subCopy.set(vobSub)
  const loadVob = await send({
    type: 'loadVobSub',
    sessionId: 'vob-1',
    idxContent: vobIdx,
    subData: subCopy.buffer
  })
  expect(loadVob.msg.type).toBe('vobSubLoaded')
  expect(loadVob.msg.count).toBeGreaterThan(0)

  const deband = await send({ type: 'setVobSubDebandEnabled', sessionId: 'vob-1', enabled: false })
  expect(deband.msg.type).toBe('debandSet')
  const thresh = await send({ type: 'setVobSubDebandThreshold', sessionId: 'vob-1', threshold: 24 })
  expect(thresh.msg.type).toBe('debandSet')
  const range = await send({ type: 'setVobSubDebandRange', sessionId: 'vob-1', range: 12 })
  expect(range.msg.type).toBe('debandSet')

  const renderVob = await send({ type: 'renderVobSubAtIndex', sessionId: 'vob-1', index: 0 })
  expect(renderVob.msg.type).toBe('vobSubFrame')
  expect(renderVob.msg.frame).toBeTruthy()
})
