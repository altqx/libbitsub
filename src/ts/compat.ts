export function getGlobalObject(): Record<string, unknown> {
  if (typeof globalThis !== 'undefined') return globalThis as unknown as Record<string, unknown>
  if (typeof self !== 'undefined') return self as unknown as Record<string, unknown>
  if (typeof window !== 'undefined') return window as unknown as Record<string, unknown>
  return {}
}

export function scheduleMicrotask(fn: () => void): void {
  if (typeof queueMicrotask === 'function') {
    queueMicrotask(fn)
    return
  }
  void Promise.resolve().then(fn)
}

export function promiseFinally<T>(promise: Promise<T>, onFinally: () => void): Promise<T> {
  return promise.then(
    (value) => {
      onFinally()
      return value
    },
    (error) => {
      onFinally()
      throw error
    }
  )
}

export async function allSettled(promises: Iterable<Promise<unknown>>): Promise<void> {
  await Promise.all(
    Array.from(promises, (promise) =>
      promise.then(
        () => undefined,
        () => undefined
      )
    )
  )
}

function createFallbackAbortError(reason?: unknown): Error {
  if (reason !== undefined) {
    return reason instanceof Error ? reason : new Error(String(reason))
  }
  if (typeof DOMException !== 'undefined') {
    return new DOMException('Aborted', 'AbortError')
  }
  const error = new Error('Aborted')
  error.name = 'AbortError'
  return error
}

export function createAbortController(): AbortController {
  if (typeof AbortController === 'function') {
    return new AbortController()
  }

  let aborted = false
  let abortReason: unknown = undefined
  const listeners = new Set<() => void>()

  const signal = {
    get aborted(): boolean {
      return aborted
    },
    get reason(): unknown {
      return abortReason
    },
    onabort: null as ((this: AbortSignal, ev: Event) => unknown) | null,
    addEventListener(type: string, listener: EventListenerOrEventListenerObject | null): void {
      if (type !== 'abort' || !listener) return
      const fn =
        typeof listener === 'function'
          ? () => listener.call(signal, { type: 'abort' } as Event)
          : () => listener.handleEvent({ type: 'abort' } as Event)
      if (aborted) return
      listenerMap.set(listener, fn)
      listeners.add(fn)
    },
    removeEventListener(type: string, listener: EventListenerOrEventListenerObject | null): void {
      if (type !== 'abort' || !listener) return
      const fn = listenerMap.get(listener)
      if (fn) {
        listeners.delete(fn)
        listenerMap.delete(listener)
      }
    },
    dispatchEvent(): boolean {
      return true
    },
    throwIfAborted(): void {
      if (aborted) throw abortReason
    }
  }
  const listenerMap = new WeakMap<EventListenerOrEventListenerObject, () => void>()

  return {
    signal: signal as unknown as AbortSignal,
    abort(reason?: unknown): void {
      if (aborted) return
      aborted = true
      abortReason = reason !== undefined ? reason : createFallbackAbortError()
      const snapshot = Array.from(listeners)
      listeners.clear()
      for (const listener of snapshot) {
        listener()
      }
      if (typeof signal.onabort === 'function') {
        signal.onabort.call(signal as unknown as AbortSignal, { type: 'abort' } as Event)
      }
    }
  }
}

export function toFetchSignal(signal?: AbortSignal): AbortSignal | undefined {
  if (!signal) return undefined
  if (typeof AbortSignal === 'function' && signal instanceof AbortSignal) {
    return signal
  }
  return undefined
}
