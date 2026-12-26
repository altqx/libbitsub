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
    await expect(
      fetchSubtitleAsset('https://example.test/huge.sup', { preferRange: true, maxBytes: 1024 })
    ).rejects.toThrow(/1024 byte limit/)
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
      preferRange: true,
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

test('fetchSubtitleAsset defaults to a single streaming GET without a bytes=0-0 probe', async () => {
  const originalFetch = globalThis.fetch
  const seenRanges: Array<string | null> = []
  const payload = new Uint8Array(64 * 1024)
  for (let i = 0; i < payload.length; i++) payload[i] = i & 0xff

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    seenRanges.push(new Headers(init?.headers).get('Range'))
    return makeStreamResponse([payload.subarray(0, 16384), payload.subarray(16384)], {
      status: 200,
      headers: { 'Content-Length': String(payload.byteLength), 'Accept-Ranges': 'bytes' }
    })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset('https://example.test/default.sup')
    expect(seenRanges).toEqual([null])
    expect(result.strategy).toBe('stream')
    expect(result.rangeSupported).toBe(true)
    expect(result.byteLength).toBe(payload.byteLength)
    expect(result.data).toEqual(payload)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset assemble:false streams chunks without allocating an assembled buffer', async () => {
  const originalFetch = globalThis.fetch
  const chunks = [new Uint8Array([1, 2, 3]), new Uint8Array([4, 5, 6, 7]), new Uint8Array([8, 9])]
  const received: number[] = []

  globalThis.fetch = (async () => makeStreamResponse(chunks, { status: 200 })) as typeof fetch

  try {
    const result = await fetchSubtitleAsset('https://example.test/stream-only.sup', { assemble: false }, (chunk) => {
      received.push(...chunk)
    })
    expect(result.data.byteLength).toBe(0)
    expect(result.byteLength).toBe(9)
    expect(result.total).toBe(9)
    expect(received).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9])
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset flushes first small chunk immediately and coalesces subsequent chunks', async () => {
  const originalFetch = globalThis.fetch
  // 10 chunks of 100 bytes each; coalesceChunkBytes=250
  const chunks = Array.from({ length: 10 }, (_, i) => new Uint8Array(100).fill(i + 1))
  const deliveredSizes: number[] = []
  const deliveredBytes: number[] = []

  globalThis.fetch = (async () => makeStreamResponse(chunks, { status: 200 })) as typeof fetch

  try {
    const result = await fetchSubtitleAsset(
      'https://example.test/coalesce.sup',
      { assemble: true, coalesceChunkBytes: 250 },
      (chunk) => {
        deliveredSizes.push(chunk.byteLength)
        deliveredBytes.push(...chunk)
      }
    )

    // First chunk flushes immediately (100B), then 3x100=300B, 3x100=300B, 3x100=300B
    expect(deliveredSizes).toEqual([100, 300, 300, 300])
    expect(deliveredBytes.length).toBe(1000)
    expect(result.data.byteLength).toBe(1000)
    expect(Array.from(result.data)).toEqual(deliveredBytes)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset resumes mid-stream drop via Range header without duplicating bytes', async () => {
  const originalFetch = globalThis.fetch
  const full = new Uint8Array(1000)
  for (let i = 0; i < full.length; i++) full[i] = (i * 7) & 0xff

  const ranges: Array<string | null> = []
  const streamed: number[] = []
  let wireBytes = 0

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get('Range')
    ranges.push(range)

    if (!range) {
      let step = 0
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (step === 0) {
            step = 1
            const part = full.subarray(0, 600)
            wireBytes += part.byteLength
            controller.enqueue(part)
            return
          }
          controller.error(new TypeError('socket hang up'))
        }
      })
      return new Response(stream, {
        status: 200,
        headers: { 'Content-Length': '1000', 'Accept-Ranges': 'bytes', ETag: '"v1"' }
      })
    }

    const match = /bytes=(\d+)-/.exec(range)
    const start = Number(match![1])
    const rest = full.subarray(start)
    wireBytes += rest.byteLength
    return makeStreamResponse([rest], {
      status: 206,
      headers: {
        'Content-Range': `bytes ${start}-999/1000`,
        'Content-Length': String(rest.byteLength),
        'Accept-Ranges': 'bytes',
        ETag: '"v1"'
      }
    })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset(
      'https://example.test/resumable.sup',
      { retryBaseDelayMs: 1, coalesceChunkBytes: 0 },
      (chunk) => {
        streamed.push(...chunk)
      }
    )

    expect(ranges).toEqual([null, 'bytes=600-'])
    expect(wireBytes).toBe(1000)
    expect(result.data).toEqual(full)
    expect(new Uint8Array(streamed)).toEqual(full)
    expect(result.rangeSupported).toBe(true)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset skips already-delivered prefix when server ignores Range on retry', async () => {
  const originalFetch = globalThis.fetch
  const full = new Uint8Array([10, 20, 30, 40, 50, 60, 70, 80])
  const streamed: number[] = []
  let calls = 0

  globalThis.fetch = (async () => {
    calls += 1
    if (calls === 1) {
      let sent = false
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (!sent) {
            sent = true
            controller.enqueue(full.subarray(0, 5))
            return
          }
          controller.error(new TypeError('connection reset'))
        }
      })
      return new Response(stream, { status: 200, headers: { 'Content-Length': '8' } })
    }
    // Server ignores Range and sends full 200 from byte 0
    return makeStreamResponse([full.subarray(0, 3), full.subarray(3, 8)], {
      status: 200,
      headers: { 'Content-Length': '8' }
    })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset(
      'https://example.test/no-range.sup',
      { retryBaseDelayMs: 1, coalesceChunkBytes: 0 },
      (chunk) => {
        streamed.push(...chunk)
      }
    )

    expect(calls).toBe(2)
    expect(Array.from(result.data)).toEqual(Array.from(full))
    expect(streamed).toEqual(Array.from(full))
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset retries 503, fails fast on 404, and does not retry onChunk consumer errors', async () => {
  const originalFetch = globalThis.fetch
  let calls = 0

  // 503 -> 200 recovery
  globalThis.fetch = (async () => {
    calls += 1
    if (calls === 1) return new Response('unavailable', { status: 503 })
    return new Response(new Uint8Array([42]), { status: 200, headers: { 'Content-Length': '1' } })
  }) as typeof fetch

  try {
    const res = await fetchSubtitleAsset('https://example.test/retry503.sup', { retryBaseDelayMs: 1 })
    expect(calls).toBe(2)
    expect(Array.from(res.data)).toEqual([42])

    // 404 fails immediately without retry
    calls = 0
    globalThis.fetch = (async () => {
      calls += 1
      return new Response('missing', { status: 404 })
    }) as typeof fetch
    await expect(fetchSubtitleAsset('https://example.test/404.sup', { retryBaseDelayMs: 1 })).rejects.toThrow(/404/)
    expect(calls).toBe(1)

    // onChunk consumer error is not retried
    calls = 0
    globalThis.fetch = (async () => {
      calls += 1
      return makeStreamResponse([new Uint8Array([1, 2, 3])], { status: 200 })
    }) as typeof fetch
    await expect(
      fetchSubtitleAsset('https://example.test/consumer-fail.sup', { retryBaseDelayMs: 1 }, () => {
        throw new Error('parser boom')
      })
    ).rejects.toThrow('parser boom')
    expect(calls).toBe(1)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset aborts immediately during retry backoff', async () => {
  const originalFetch = globalThis.fetch
  const controller = new AbortController()
  globalThis.fetch = (async () => {
    setTimeout(() => controller.abort(), 15)
    return new Response('busy', { status: 503 })
  }) as typeof fetch

  try {
    const t0 = performance.now()
    await expect(
      fetchSubtitleAsset('https://example.test/abort-backoff.sup', {
        signal: controller.signal,
        retryBaseDelayMs: 5000
      })
    ).rejects.toThrow(/abort/i)
    expect(performance.now() - t0).toBeLessThan(500)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset preferRange:true fetches chunks in bounded parallel windows with in-order delivery and per-chunk retry', async () => {
  const originalFetch = globalThis.fetch
  const body = new Uint8Array(24)
  for (let i = 0; i < body.length; i++) body[i] = i + 1

  let active = 0
  let maxActive = 0
  let failedChunk2Once = false
  const deliveredOrder: number[] = []

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get('Range')
    if (range === 'bytes=0-0') {
      return new Response(body.subarray(0, 1), {
        status: 206,
        headers: { 'Content-Range': 'bytes 0-0/24', 'Accept-Ranges': 'bytes', 'Content-Length': '1' }
      })
    }

    const match = /bytes=(\d+)-(\d+)/.exec(range ?? '')!
    const start = Number(match[1])
    const end = Number(match[2])
    active += 1
    if (active > maxActive) maxActive = active

    // Make earlier chunks slower than later chunks to prove strict in-order delivery
    const delayMs = start === 0 ? 30 : start === 4 ? 5 : 10
    await new Promise((r) => setTimeout(r, delayMs))
    active -= 1

    if (start === 8 && !failedChunk2Once) {
      failedChunk2Once = true
      return new Response('transient', { status: 503 })
    }

    return new Response(body.subarray(start, end + 1), {
      status: 206,
      headers: { 'Content-Range': `bytes ${start}-${end}/24`, 'Accept-Ranges': 'bytes' }
    })
  }) as typeof fetch

  try {
    const result = await fetchSubtitleAsset(
      'https://example.test/parallel.sup',
      {
        preferRange: true,
        rangeChunkThreshold: 8,
        rangeChunkSize: 4,
        rangeConcurrency: 3,
        retryBaseDelayMs: 1
      },
      (chunk) => {
        deliveredOrder.push(...chunk)
      }
    )

    expect(maxActive).toBeGreaterThan(1)
    expect(maxActive).toBeLessThanOrEqual(3)
    expect(failedChunk2Once).toBe(true)
    expect(deliveredOrder).toEqual(Array.from(body))
    expect(Array.from(result.data)).toEqual(Array.from(body))
    expect(result.strategy).toBe('range-chunks')
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset restarts cleanly via onReset on ETag/412/416 mismatch with monotonic progress and no double-feed', async () => {
  const originalFetch = globalThis.fetch

  for (const mode of ['etag', 'last-modified', '412', '416'] as const) {
    const v1 = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8])
    const v2 = new Uint8Array([91, 92, 93, 94, 95, 96])
    let phase = 0
    let resetCalls = 0
    const streamed: number[] = []
    const progressLoaded: number[] = []

    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      const range = new Headers(init?.headers).get('Range')
      if (phase === 0) {
        phase = 1
        let sent = false
        const stream = new ReadableStream<Uint8Array>({
          pull(controller) {
            if (!sent) {
              sent = true
              controller.enqueue(v1.subarray(0, 5))
              return
            }
            controller.error(new TypeError('dropped mid-stream'))
          }
        })
        const headers: Record<string, string> = {
          'Content-Length': String(v1.byteLength),
          'Accept-Ranges': 'bytes'
        }
        if (mode === 'etag') headers['ETag'] = '"v1"'
        if (mode === 'last-modified') headers['Last-Modified'] = 'Mon, 01 Jan 2024 00:00:00 GMT'
        return new Response(stream, { status: 200, headers })
      }

      if (phase === 1 && range) {
        phase = 2
        if (mode === '412') return new Response('precondition failed', { status: 412 })
        if (mode === '416') return new Response('range not satisfiable', { status: 416 })
        const headers: Record<string, string> = {
          'Content-Range': `bytes 5-5/${v2.byteLength}`,
          'Content-Length': '1',
          'Accept-Ranges': 'bytes'
        }
        if (mode === 'etag') headers['ETag'] = '"v2"'
        if (mode === 'last-modified') headers['Last-Modified'] = 'Tue, 02 Jan 2024 00:00:00 GMT'
        return new Response(v2.subarray(5, 6), { status: 206, headers })
      }

      // Clean restart from byte 0 (no Range header)
      expect(range).toBeNull()
      const headers: Record<string, string> = {
        'Content-Length': String(v2.byteLength),
        'Accept-Ranges': 'bytes'
      }
      if (mode === 'etag') headers['ETag'] = '"v2"'
      if (mode === 'last-modified') headers['Last-Modified'] = 'Tue, 02 Jan 2024 00:00:00 GMT'
      return makeStreamResponse([v2.subarray(0, 3), v2.subarray(3)], { status: 200, headers })
    }) as typeof fetch

    try {
      const result = await fetchSubtitleAsset(
        `https://example.test/changed-${mode}.sup`,
        {
          retryBaseDelayMs: 1,
          coalesceChunkBytes: 0,
          onProgress: (p) => progressLoaded.push(p.loaded),
          onReset: () => {
            resetCalls += 1
            streamed.length = 0
          }
        },
        (chunk) => {
          streamed.push(...chunk)
        }
      )

      expect(resetCalls).toBe(1)
      expect(Array.from(result.data)).toEqual(Array.from(v2))
      expect(streamed).toEqual(Array.from(v2))
      expect(result.byteLength).toBe(v2.byteLength)
      // Progress must never go backwards
      for (let i = 1; i < progressLoaded.length; i++) {
        expect(progressLoaded[i]).toBeGreaterThanOrEqual(progressLoaded[i - 1])
      }
    } finally {
      globalThis.fetch = originalFetch
    }
  }
})

test('fetchSubtitleAsset refuses to double-feed onChunk on ETag mismatch when onReset is omitted', async () => {
  const originalFetch = globalThis.fetch
  let calls = 0

  globalThis.fetch = (async () => {
    calls += 1
    if (calls === 1) {
      let sent = false
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (!sent) {
            sent = true
            controller.enqueue(new Uint8Array([1, 2, 3]))
            return
          }
          controller.error(new TypeError('drop'))
        }
      })
      return new Response(stream, {
        status: 200,
        headers: { 'Content-Length': '6', 'Accept-Ranges': 'bytes', ETag: '"a"' }
      })
    }
    return new Response(new Uint8Array([4, 5, 6]), {
      status: 206,
      headers: { 'Content-Range': 'bytes 3-5/6', ETag: '"b"' }
    })
  }) as typeof fetch

  try {
    await expect(
      fetchSubtitleAsset('https://example.test/no-reset.sup', { retryBaseDelayMs: 1 }, () => {})
    ).rejects.toThrow(/changed on server/i)
    expect(calls).toBe(2)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset 200-fallback prefix-skip handles misaligned chunks and enforces maxBytes', async () => {
  const originalFetch = globalThis.fetch
  const full = new Uint8Array([10, 11, 12, 13, 14, 15, 16, 17, 18, 19])
  const streamed: number[] = []
  let calls = 0

  globalThis.fetch = (async () => {
    calls += 1
    if (calls === 1) {
      let sent = false
      const stream = new ReadableStream<Uint8Array>({
        pull(controller) {
          if (!sent) {
            sent = true
            controller.enqueue(full.subarray(0, 5))
            return
          }
          controller.error(new TypeError('drop'))
        }
      })
      return new Response(stream, { status: 200, headers: { 'Content-Length': '10' } })
    }
    // Misaligned chunks: [0..1] (2B), [2..3] (2B), [4..6] (3B crosses boundary 5!), [7..9] (3B)
    return makeStreamResponse([full.subarray(0, 2), full.subarray(2, 4), full.subarray(4, 7), full.subarray(7, 10)], {
      status: 200,
      headers: { 'Content-Length': '10' }
    })
  }) as typeof fetch

  try {
    const res = await fetchSubtitleAsset(
      'https://example.test/misaligned-200.sup',
      { retryBaseDelayMs: 1, coalesceChunkBytes: 0, maxBytes: 10 },
      (chunk) => {
        streamed.push(...chunk)
      }
    )
    expect(Array.from(res.data)).toEqual(Array.from(full))
    expect(streamed).toEqual(Array.from(full))

    // Oversized 200 fallback stream must still abort at maxBytes
    calls = 0
    let cancelled = false
    globalThis.fetch = (async () => {
      calls += 1
      if (calls === 1) {
        let sent = false
        const stream = new ReadableStream<Uint8Array>({
          pull(controller) {
            if (!sent) {
              sent = true
              controller.enqueue(new Uint8Array(4))
              return
            }
            controller.error(new TypeError('drop'))
          }
        })
        return new Response(stream, { status: 200 })
      }
      const endless = new ReadableStream<Uint8Array>({
        pull(controller) {
          controller.enqueue(new Uint8Array(4))
        },
        cancel() {
          cancelled = true
        }
      })
      return new Response(endless, { status: 200 })
    }) as typeof fetch

    await expect(
      fetchSubtitleAsset('https://example.test/oversized-200.sup', { retryBaseDelayMs: 1, maxBytes: 10 })
    ).rejects.toThrow(/10 byte limit/)
    expect(cancelled).toBe(true)
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('fetchSubtitleAsset preferRange:true retries truncated range slices and reports monotonic progress', async () => {
  const originalFetch = globalThis.fetch
  const body = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])
  let truncatedOnce = false
  const progressLoaded: number[] = []

  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get('Range')
    if (range === 'bytes=0-0') {
      return new Response(body.subarray(0, 1), {
        status: 206,
        headers: { 'Content-Range': 'bytes 0-0/12', 'Accept-Ranges': 'bytes', 'Content-Length': '1' }
      })
    }
    const match = /bytes=(\d+)-(\d+)/.exec(range ?? '')!
    const start = Number(match[1])
    const end = Number(match[2])
    if (start === 4 && !truncatedOnce) {
      truncatedOnce = true
      // Return only 2 of 4 requested bytes
      return new Response(body.subarray(4, 6), {
        status: 206,
        headers: { 'Content-Range': 'bytes 4-7/12', 'Accept-Ranges': 'bytes' }
      })
    }
    return new Response(body.subarray(start, end + 1), {
      status: 206,
      headers: { 'Content-Range': `bytes ${start}-${end}/12`, 'Accept-Ranges': 'bytes' }
    })
  }) as typeof fetch

  try {
    const res = await fetchSubtitleAsset('https://example.test/trunc-range.sup', {
      preferRange: true,
      rangeChunkThreshold: 4,
      rangeChunkSize: 4,
      rangeConcurrency: 2,
      retryBaseDelayMs: 1,
      onProgress: (p) => progressLoaded.push(p.loaded)
    })
    expect(truncatedOnce).toBe(true)
    expect(Array.from(res.data)).toEqual(Array.from(body))
    expect(progressLoaded).toEqual([4, 8, 12])
  } finally {
    globalThis.fetch = originalFetch
  }
})
