import { describe, expect, spyOn, test } from 'bun:test'
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import * as babel from 'prettier/plugins/babel.mjs'

import { getRuntimeCapabilities } from './capabilities'
import { ensureImageDataPolyfill } from './compatibility/imagedata-polyfill'
import { fetchSubtitleAsset } from './range-loader'
import { PgsRenderer } from './renderers'
import { createMockContext2D, createMockVideo, installRendererDomHarness, saveGlobals } from './test-harness'
import { convertFrameData } from './utils'
import { initWasm, resetWasmForTests } from './wasm'
import { resetWebGL2SupportCacheForTests } from './webgl2-renderer'
import { createWorkerScript } from './worker'

ensureImageDataPolyfill()

const repoRoot = new URL('../../', import.meta.url)

interface AstNode {
  type?: string
  name?: string
  operator?: string
  param?: unknown
  await?: boolean
  meta?: { name?: string }
  loc?: { start?: { line?: number } }
  [key: string]: unknown
}

function walkAst(
  node: unknown,
  parent: AstNode | null,
  visitor: (node: AstNode, parent: AstNode | null) => void
): void {
  if (!node || typeof node !== 'object') return
  const astNode = node as AstNode
  if (typeof astNode.type === 'string') {
    visitor(astNode, parent)
  }
  for (const key of Object.keys(astNode)) {
    if (key === 'loc' || key === 'start' || key === 'end' || key === 'tokens' || key === 'comments') continue
    const value = astNode[key]
    if (Array.isArray(value)) {
      for (const item of value) walkAst(item, astNode, visitor)
    } else if (value && typeof value === 'object') {
      walkAst(value, astNode, visitor)
    }
  }
}

function findPostEs2017Syntax(
  code: string,
  options: { allowDynamicImport?: boolean; allowImportMeta?: boolean; allowModuleSyntax?: boolean } = {}
): string[] {
  const ast = babel.parsers.babel.parse(code, {} as never)
  const issues: string[] = []
  walkAst(ast, null, (node, parent) => {
    const line = node.loc?.start?.line ?? 0
    if (node.type === 'SpreadElement' && parent?.type === 'ObjectExpression') {
      issues.push(`L${line}: object spread (Chrome 60+)`)
    }
    if (node.type === 'RestElement' && parent?.type === 'ObjectPattern') {
      issues.push(`L${line}: object rest (Chrome 60+)`)
    }
    if (node.type === 'CatchClause' && !node.param) {
      issues.push(`L${line}: optional catch binding (Chrome 66+)`)
    }
    if (node.type === 'OptionalMemberExpression' || node.type === 'OptionalCallExpression') {
      issues.push(`L${line}: optional chaining (Chrome 80+)`)
    }
    if (node.type === 'LogicalExpression' && node.operator === '??') {
      issues.push(`L${line}: nullish coalescing (Chrome 80+)`)
    }
    if (node.type === 'ImportExpression' && !options.allowDynamicImport) {
      issues.push(`L${line}: dynamic import() (not valid in classic scripts / Chrome < 63)`)
    }
    if (node.type === 'MetaProperty' && node.meta?.name === 'import' && !options.allowImportMeta) {
      issues.push(`L${line}: import.meta (Chrome 64+)`)
    }
    if (node.type === 'BigIntLiteral') {
      issues.push(`L${line}: BigInt literal (Chrome 67+)`)
    }
    if (
      node.type === 'AssignmentExpression' &&
      (node.operator === '??=' || node.operator === '||=' || node.operator === '&&=')
    ) {
      issues.push(`L${line}: logical assignment ${node.operator} (Chrome 85+)`)
    }
    if (node.type === 'ClassProperty' || node.type === 'ClassPrivateProperty' || node.type === 'StaticBlock') {
      issues.push(`L${line}: ${node.type} (Chrome 72+)`)
    }
    if (node.type === 'ForOfStatement' && node.await) {
      issues.push(`L${line}: for-await-of (Chrome 63+)`)
    }
    if (!options.allowModuleSyntax && (node.type === 'ImportDeclaration' || node.type?.startsWith('Export'))) {
      issues.push(`L${line}: ${node.type} in classic script`)
    }
  })
  return issues
}

describe('Chromium 57+ support floor syntax and API gates', () => {
  test('classic worker script and classic WASM glue use pure ES2017 classic script syntax', () => {
    expect(findPostEs2017Syntax(createWorkerScript('classic'))).toEqual([])
    expect(findPostEs2017Syntax(createWorkerScript('module'), { allowDynamicImport: true })).toEqual([])

    for (const relPath of ['pkg/libbitsub.classic.js', 'pkg-compat/libbitsub.classic.js']) {
      const source = readFileSync(new URL(relPath, repoRoot), 'utf8')
      expect(findPostEs2017Syntax(source)).toEqual([])
    }
  })

  test('built dist/ts/*.js output targets ES2017 (no ES2018+ syntax)', () => {
    const distTsDir = new URL('dist/ts/', repoRoot).pathname
    expect(existsSync(distTsDir)).toBe(true)
    const files = readdirSync(distTsDir)
      .filter((name) => name.endsWith('.js'))
      .sort()
    expect(files.length).toBeGreaterThan(0)

    for (const file of files) {
      const code = readFileSync(join(distTsDir, file), 'utf8')
      const issues = findPostEs2017Syntax(code, {
        allowDynamicImport: true,
        allowImportMeta: true,
        allowModuleSyntax: true
      })
      expect({ file, issues }).toEqual({ file, issues: [] })
    }
  })

  test('core src/ts modules do not use unguarded post-Chromium-57 runtime APIs', () => {
    const forbiddenGlobals = new Set(['globalThis', 'queueMicrotask', 'AbortController', 'structuredClone'])
    const forbiddenMembers = new Set([
      'allSettled',
      'flatMap',
      'flat',
      'finally',
      'at',
      'fromEntries',
      'hasOwn',
      'replaceAll',
      'matchAll',
      'findLast',
      'findLastIndex',
      'toSorted',
      'toReversed',
      'toSpliced'
    ])
    const srcTsDir = new URL('src/ts/', repoRoot).pathname
    const files = readdirSync(srcTsDir)
      .filter(
        (name) =>
          name.endsWith('.ts') && !name.endsWith('.test.ts') && name !== 'compat.ts' && name !== 'test-harness.ts'
      )
      .sort()

    for (const file of files) {
      const source = readFileSync(join(srcTsDir, file), 'utf8')
      const ast = babel.parsers['babel-ts'].parse(source, {} as never)
      const hits: string[] = []
      walkAst(ast, null, (node, parent) => {
        if (node.type === 'Identifier' && node.name && forbiddenGlobals.has(node.name)) {
          if (parent?.type === 'TSTypeReference') return
          hits.push(`L${node.loc?.start?.line ?? 0}: ${node.name}`)
        }
        if (node.type === 'MemberExpression') {
          const prop = (node as { property?: AstNode }).property
          if (prop?.type === 'Identifier' && prop.name && forbiddenMembers.has(prop.name)) {
            hits.push(`L${node.loc?.start?.line ?? 0}: .${prop.name}()`)
          }
        }
      })
      expect({ file, hits }).toEqual({ file, hits: [] })
    }
  })
})

describe('Chromium 57 simulated runtime environment', () => {
  test('capabilities, convertFrameData, range-loader, and PgsRenderer work without Chrome 63-76 APIs', async () => {
    resetWasmForTests()
    resetWebGL2SupportCacheForTests()

    const validateSpy = spyOn(WebAssembly, 'validate').mockReturnValue(false)
    let draws = 0
    const context = createMockContext2D({
      onDrawImage: () => {
        draws += 1
      }
    })
    const dom = installRendererDomHarness({
      context2d: context,
      webgl2Context: null,
      canvasWidth: 640,
      canvasHeight: 360,
      imageData: false
    })

    const saved = saveGlobals([
      'AbortController',
      'AbortSignal',
      'ResizeObserver',
      'queueMicrotask',
      'OffscreenCanvas',
      'createImageBitmap',
      'fetch'
    ])
    const savedFinally = Promise.prototype.finally
    const savedAllSettled = Promise.allSettled
    const savedFlatMap = Array.prototype.flatMap

    const win = globalThis.window as unknown as Record<string, unknown>
    const resizeListeners = new Set<() => void>()
    win.addEventListener = (type: string, fn: () => void) => {
      if (type === 'resize') resizeListeners.add(fn)
    }
    win.removeEventListener = (type: string, fn: () => void) => {
      if (type === 'resize') resizeListeners.delete(fn)
    }

    try {
      await initWasm()

      Reflect.deleteProperty(globalThis, 'AbortController')
      Reflect.deleteProperty(globalThis, 'AbortSignal')
      Reflect.deleteProperty(globalThis, 'ResizeObserver')
      Reflect.deleteProperty(globalThis, 'queueMicrotask')
      Reflect.deleteProperty(globalThis, 'OffscreenCanvas')
      Reflect.deleteProperty(globalThis, 'createImageBitmap')
      Reflect.deleteProperty(Promise.prototype, 'finally')
      Reflect.deleteProperty(Promise, 'allSettled')
      Reflect.deleteProperty(Array.prototype, 'flatMap')

      const caps = getRuntimeCapabilities()
      expect(caps.preferredPresentPath).toBe('main-canvas2d')
      expect(caps.createImageBitmap).toBe(false)
      expect(caps.offscreenCanvas).toBe(false)

      const converted = convertFrameData({
        width: 1920,
        height: 1080,
        preTrimmed: true,
        compositions: [
          {
            x: 10,
            y: 20,
            width: 2,
            height: 2,
            rgba: new Uint8Array(2 * 2 * 4).fill(255)
          }
        ]
      })
      expect(converted.compositionData).toHaveLength(1)

      const payload = new Uint8Array(32)
      for (let i = 0; i < payload.length; i++) payload[i] = i
      globalThis.fetch = (async (_url: string | URL | Request, init?: RequestInit) => {
        const headers = new Headers(init?.headers)
        const range = headers.get('range')
        if (range === 'bytes=0-0') {
          return new Response(payload.subarray(0, 1), {
            status: 206,
            headers: { 'content-range': `bytes 0-0/${payload.byteLength}`, 'accept-ranges': 'bytes' }
          })
        }
        const match = range ? /^bytes=(\d+)-(\d+)$/.exec(range) : null
        if (match) {
          const start = Number(match[1])
          const end = Number(match[2])
          return new Response(payload.subarray(start, end + 1), {
            status: 206,
            headers: { 'content-range': `bytes ${start}-${end}/${payload.byteLength}` }
          })
        }
        return new Response(payload, { status: 200 })
      }) as typeof fetch

      const fetched = await fetchSubtitleAsset('https://example.test/sub.sup', {
        preferRange: true,
        rangeChunkThreshold: 16,
        rangeChunkSize: 8
      })
      expect(fetched.strategy).toBe('range-chunks')
      expect(Array.from(fetched.data)).toEqual(Array.from(payload))

      const pgsBytes = new Uint8Array([
        0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x16, 0x00, 0x13, 0x07, 0x80, 0x04, 0x38, 0x10,
        0x00, 0x00, 0x80, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x20, 0x50, 0x47, 0x00, 0x01,
        0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x10, 0x80, 0x80, 0x00, 0x01, 0xeb,
        0x80, 0x80, 0xff, 0x50, 0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00, 0x13, 0x00, 0x01,
        0x00, 0xc0, 0x00, 0x00, 0x0c, 0x00, 0x04, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x50,
        0x47, 0x00, 0x01, 0x5f, 0x90, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00
      ])

      const video = createMockVideo({ width: 640, height: 360, paused: true, currentTime: 1.5, withParent: true })
      let loaded = false
      const renderer = new PgsRenderer({
        video,
        subContent: pgsBytes.buffer,
        onLoaded: () => {
          loaded = true
        }
      })

      for (let i = 0; i < 20 && !loaded; i++) {
        await new Promise((resolve) => setTimeout(resolve, 10))
      }

      expect(loaded).toBe(true)
      expect(resizeListeners.size).toBe(1)
      expect(draws).toBeGreaterThan(0)

      renderer.dispose()
      expect(resizeListeners.size).toBe(0)
    } finally {
      Object.defineProperty(Promise.prototype, 'finally', {
        configurable: true,
        writable: true,
        value: savedFinally
      })
      Object.defineProperty(Promise, 'allSettled', {
        configurable: true,
        writable: true,
        value: savedAllSettled
      })
      Object.defineProperty(Array.prototype, 'flatMap', {
        configurable: true,
        writable: true,
        value: savedFlatMap
      })
      saved()
      delete win.addEventListener
      delete win.removeEventListener
      dom.restore()
      validateSpy.mockRestore()
      resetWasmForTests()
      resetWebGL2SupportCacheForTests()
    }
  })
})
