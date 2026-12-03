import { beforeAll, describe, expect, test } from 'bun:test'

import { VobSubRenderer } from './renderers'
import { initWasm } from './wasm'

type MainThreadLoader = {
  loadOnMainThread(subData: Uint8Array, idxData?: string, useMksSource?: boolean): Promise<void>
}

describe('VobSub main-thread load', () => {
  beforeAll(async () => {
    await initWasm()
  })

  test('rejects when the parser throws instead of never settling', async () => {
    const renderer = Object.create(VobSubRenderer.prototype) as MainThreadLoader & Record<string, unknown>
    renderer.debug = false
    renderer.state = {}
    renderer.emitWarning = () => {}

    await expect(renderer.loadOnMainThread(new Uint8Array([1, 2, 3]), undefined, true)).rejects.toThrow(
      'Invalid EBML element ID'
    )
  }, 2000)
})
