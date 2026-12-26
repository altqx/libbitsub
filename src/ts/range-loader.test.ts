import { expect, test } from 'bun:test'
import { fetchByteRange, fetchSubtitleAsset, probeRangeSupport } from './range-loader'

function makeStreamResponse(chunks: Uint8Array[], init: ResponseInit = {}): Response {
  let index = 0
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (index >= chunks.length) {
        controller.close()
        return
      }
      controller.enqueue(chunks[index++])
    }
  })
  return new Response(stream, init)
}

test('probeRangeSupport detects 206 partial content', async () => {
  const originalFetch = globalThis.fetch
  globalThis.fetch = (async () =>
    new Response(new Uint8Array([0]), {
      status: 206,
      headers: {
        'Content-Range': 'bytes 0-0/4096',
        'Accept-Ranges': 'bytes',
        'Content-Length': '1'
      }
    })) as typeof fetch

  try {
    const probe = await probeRangeSupport('https://example.test/movie.sup')
    expect(probe.supportsRange).toBe(true)
    expect(probe.size).toBe(4096)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset streams chunks and reports progress', async () => {
  const originalFetch = globalThis.fetch
  const chunkA = new Uint8Array([1, 2, 3, 4])
  const chunkB = new Uint8Array([5, 6])
  const received: number[] = []
  const progressLoaded: number[] = []

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.headers && new Headers(init.headers).has('Range')) {
      return new Response(null, { status: 200, headers: { 'Accept-Ranges': 'none', 'Content-Length': '6' } })
    }
    return makeStreamResponse([chunkA, chunkB], {
      status: 200,
      headers: { 'Content-Length': '6', 'Accept-Ranges': 'none' }
    })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset(
      'https://example.test/track.sup',
      {
        preferRange: true,
        onProgress: (progress) => progressLoaded.push(progress.loaded)
      },
      async (chunk) => {
        received.push(...chunk)
      }
    )

    expect(Array.from(result.data)).toEqual([1, 2, 3, 4, 5, 6])
    expect(received).toEqual([1, 2, 3, 4, 5, 6])
    expect(result.strategy).toBe('stream')
    expect(progressLoaded.at(-1)).toBe(6)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset uses range-chunks for large range-capable assets', async () => {
  const originalFetch = globalThis.fetch
  const total = 8
  const body = new Uint8Array([10, 11, 12, 13, 14, 15, 16, 17])
  let rangeCalls = 0

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const headers = new Headers(init?.headers)
    const range = headers.get('Range')
    if (range === 'bytes=0-0') {
      return new Response(new Uint8Array([body[0]]), {
        status: 206,
        headers: {
          'Content-Range': `bytes 0-0/${total}`,
          'Accept-Ranges': 'bytes',
          'Content-Length': '1'
        }
      })
    }

    const match = range ? /bytes=(\d+)-(\d+)/.exec(range) : null
    if (match) {
      rangeCalls += 1
      const start = Number(match[1])
      const end = Number(match[2])
      const slice = body.subarray(start, end + 1)
      return new Response(slice, {
        status: 206,
        headers: {
          'Content-Range': `bytes ${start}-${end}/${total}`,
          'Content-Length': String(slice.byteLength),
          'Accept-Ranges': 'bytes'
        }
      })
    }

    throw new Error(`Unexpected fetch: range=${range}`)
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset('https://example.test/large.mks', {
      preferRange: true,
      rangeChunkThreshold: 4,
      rangeChunkSize: 3
    })

    expect(Array.from(result.data)).toEqual(Array.from(body))
    expect(result.strategy).toBe('range-chunks')
    expect(result.rangeSupported).toBe(true)
    expect(rangeCalls).toBeGreaterThan(1)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset rejects an advertised range size above maxBytes before downloading it', async () => {
  const originalFetch = globalThis.fetch
  const ranges: string[] = []
  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get('Range') ?? ''
    ranges.push(range)
    return new Response(new Uint8Array([0]), {
      status: 206,
      headers: { 'Content-Range': 'bytes 0-0/9007199254740991', 'Accept-Ranges': 'bytes', 'Content-Length': '1' }
    })
  }) as typeof fetch

  try {
    await expect(fetchSubtitleAsset('https://example.test/huge.sup', { maxBytes: 1024 })).rejects.toThrow(
      /1024 byte limit/
    )
    expect(ranges).toEqual(['bytes=0-0'])
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset keeps only the requested bytes of an oversized range response', async () => {
  const originalFetch = globalThis.fetch
  const total = 8
  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get('Range')
    if (range === 'bytes=0-0') {
      return new Response(new Uint8Array([0]), {
        status: 206,
        headers: { 'Content-Range': `bytes 0-0/${total}`, 'Accept-Ranges': 'bytes', 'Content-Length': '1' }
      })
    }
    const start = Number(/bytes=(\d+)-/.exec(range ?? '')![1])
    // Ignore the requested end and return a much larger body.
    return new Response(new Uint8Array(1024 * 1024).fill(start + 1), { status: 206 })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset('https://example.test/track.sup', {
      rangeChunkThreshold: 4,
      rangeChunkSize: 4
    })
    expect(Array.from(result.data)).toEqual([1, 1, 1, 1, 5, 5, 5, 5])
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset cancels a streamed body once it exceeds maxBytes', async () => {
  const originalFetch = globalThis.fetch
  let pulls = 0
  let cancelled = false
  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    if (new Headers(init?.headers).has('Range')) {
      return new Response(null, { status: 200, headers: { 'Accept-Ranges': 'none' } })
    }
    const endless = new ReadableStream<Uint8Array>({
      pull(controller) {
        pulls += 1
        controller.enqueue(new Uint8Array(256))
      },
      cancel() {
        cancelled = true
      }
    })
    return new Response(endless, { status: 200 })
  }) as typeof fetch

  try {
    await expect(fetchSubtitleAsset('https://example.test/endless.sup', { maxBytes: 1000 })).rejects.toThrow(
      /1000 byte limit/
    )
    expect(cancelled).toBe(true)
    expect(pulls).toBeLessThan(10)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset rejects a declared Content-Length above maxBytes', async () => {
  const originalFetch = globalThis.fetch
  globalThis.fetch = (async () =>
    new Response(new Uint8Array(16), { status: 200, headers: { 'Content-Length': '2000' } })) as typeof fetch

  try {
    await expect(
      fetchSubtitleAsset('https://example.test/track.sup', { preferRange: false, maxBytes: 1000 })
    ).rejects.toThrow(/1000 byte limit/)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchByteRange retries transient 503 and returns 206 slice', async () => {
  const originalFetch = globalThis.fetch
  let calls = 0
  globalThis.fetch = (async () => {
    calls++
    if (calls === 1) return new Response('busy', { status: 503 })
    return new Response(new Uint8Array([42, 43, 44]), {
      status: 206,
      headers: { 'Content-Range': 'bytes 10-12/100', ETag: '"v1"' }
    })
  }) as typeof fetch

  try {
    const res = await fetchByteRange('https://example.test/movie.sub', 10, 12, {
      expectedEtag: '"v1"',
      retryDelayMs: 1
    })
    expect(calls).toBe(2)
    expect(res.kind).toBe('ok')
    if (res.kind === 'ok') {
      expect(Array.from(res.data)).toEqual([42, 43, 44])
    }
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchByteRange signals fallback on 200 OK, 416, or ETag change', async () => {
  const originalFetch = globalThis.fetch
  try {
    globalThis.fetch = (async () => new Response(new Uint8Array([1, 2]), { status: 200 })) as typeof fetch
    const r200 = await fetchByteRange('https://example.test/movie.sub', 0, 1)
    expect(r200.kind).toBe('fallback')

    globalThis.fetch = (async () => new Response(null, { status: 416 })) as typeof fetch
    const r416 = await fetchByteRange('https://example.test/movie.sub', 999, 1000)
    expect(r416.kind).toBe('fallback')

    globalThis.fetch = (async () =>
      new Response(new Uint8Array([1, 2]), { status: 206, headers: { ETag: '"v2"' } })) as typeof fetch
    const rEtag = await fetchByteRange('https://example.test/movie.sub', 0, 1, { expectedEtag: '"v1"' })
    expect(rEtag.kind).toBe('fallback')
  } finally {
    globalThis.fetch = originalFetch
  }
})
