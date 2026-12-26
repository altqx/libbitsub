/**
 * Optional React bindings for libbitsub bitmap subtitles.
 *
 * Peer dependency: react >= 18.
 *
 * @module
 *
 * @example
 * ```tsx
 * import { useRef } from 'react'
 * import { useBitSub } from 'libbitsub/react'
 *
 * function Player({ src, subUrl }: { src: string; subUrl: string }) {
 *   const videoRef = useRef<HTMLVideoElement>(null)
 *   useBitSub(videoRef, { subUrl })
 *   return (
 *     <div style={{ position: 'relative' }}>
 *       <video ref={videoRef} src={src} controls playsInline />
 *     </div>
 *   )
 * }
 * ```
 *
 * Prefer either `useBitSub` *or* `BitSubOverlay` for a given video — not both.
 */

import { useEffect, useRef, useState, type CSSProperties, type ReactElement, type RefObject } from 'react'
import { attachBitSub, type AttachBitSubOptions, type BitSubController, type BitSubSourceOptions } from './shared'
import type { SubtitleDisplaySettings, SubtitleDiagnosticWarning, SubtitleRendererEvent } from '../wrapper'

/** Subtitle source fields accepted by the React bindings. */
export type BitSubReactSource = BitSubSourceOptions

/** Options for useBitSub(). */
export interface UseBitSubOptions extends BitSubReactSource {
  /** When false, do not load even if source fields are set. Default true. */
  enabled?: boolean
}

/** Return value of useBitSub(). */
export interface UseBitSubResult {
  controller: BitSubController | null
  error: Error | null
}

/**
 * Bind a libbitsub renderer to a video element ref for the lifetime of the source.
 * Cleans up automatically on unmount or when the source identity changes.
 * Runtime-mutable options (`displaySettings`, `timeOffset`, `cacheLimit`,
 * `prefetchWindow`, `debug`) are updated in-place without tearing down the renderer.
 */
export function useBitSub(
  videoRef: RefObject<HTMLVideoElement | null>,
  options: UseBitSubOptions | null
): UseBitSubResult {
  const controllerRef = useRef<BitSubController | null>(null)
  const [controller, setController] = useState<BitSubController | null>(null)
  const [error, setError] = useState<Error | null>(null)

  const optionsRef = useRef<UseBitSubOptions | null>(options)
  optionsRef.current = options

  const onEventRef = useRef<((event: SubtitleRendererEvent) => void) | undefined>(undefined)
  const onWarningRef = useRef<((warning: SubtitleDiagnosticWarning) => void) | undefined>(undefined)
  const onErrorRef = useRef<((error: Error) => void) | undefined>(undefined)
  const onLoadingRef = useRef<(() => void) | undefined>(undefined)
  const onLoadedRef = useRef<(() => void) | undefined>(undefined)

  onEventRef.current = options?.onEvent
  onWarningRef.current = options?.onWarning
  onErrorRef.current = options?.onError
  onLoadingRef.current = options?.onLoading
  onLoadedRef.current = options?.onLoaded

  const hasOptions = options !== null
  const enabled = options?.enabled !== false
  const container = options?.container
  const canvas = options?.canvas

  // Structural / source-identity dependencies (no JSON.stringify, reference identity for ArrayBuffers)
  const subUrl = options?.subUrl
  const idxUrl = options?.idxUrl
  const fileName = options?.fileName
  const subContent = options?.subContent
  const idxContent = options?.idxContent
  const workerUrl = options?.workerUrl
  const frameAwareSync = options?.frameAwareSync
  const backend = options?.backend
  const devicePixelRatioCap = options?.devicePixelRatioCap
  const offscreenRender = options?.offscreenRender
  const streamingLoad = options?.streamingLoad
  const rangeRequests = options?.rangeRequests
  const maxSubtitleBytes = options?.maxSubtitleBytes

  // Runtime-mutable options applied in-place via lightweight effects below
  const displaySettings = options?.displaySettings
  const dsScale = displaySettings?.scale
  const dsAspectMode = displaySettings?.aspectMode
  const dsVerticalOffset = displaySettings?.verticalOffset
  const dsHorizontalOffset = displaySettings?.horizontalOffset
  const dsHorizontalAlign = displaySettings?.horizontalAlign
  const dsBottomPadding = displaySettings?.bottomPadding
  const dsSafeArea = displaySettings?.safeArea
  const dsOpacity = displaySettings?.opacity
  const hasDisplaySettings = displaySettings !== undefined

  const timeOffset = options?.timeOffset
  const cacheLimit = options?.cacheLimit
  const prefetchBefore = options?.prefetchWindow?.before
  const prefetchAfter = options?.prefetchWindow?.after
  const hasPrefetchWindow = options?.prefetchWindow !== undefined
  const debug = options?.debug

  useEffect(() => {
    setError(null)
    const video = videoRef.current
    const currentOptions = optionsRef.current
    if (!video || !currentOptions || !enabled) {
      controllerRef.current?.dispose()
      controllerRef.current = null
      setController(null)
      return
    }

    const {
      enabled: _enabled,
      onEvent: _onEvent,
      onWarning: _onWarning,
      onError: _onError,
      onLoading: _onLoading,
      onLoaded: _onLoaded,
      ...source
    } = currentOptions

    const attachOptions: AttachBitSubOptions = {
      ...source,
      onEvent: (event) => onEventRef.current?.(event),
      onWarning: (warning) => onWarningRef.current?.(warning),
      onError: (err) => {
        setError(err)
        onErrorRef.current?.(err)
      },
      onLoading: () => onLoadingRef.current?.(),
      onLoaded: () => onLoadedRef.current?.()
    }

    try {
      const next = attachBitSub(video, attachOptions)
      controllerRef.current = next
      setController(next)
      return () => {
        next.dispose()
        if (controllerRef.current === next) {
          controllerRef.current = null
          setController(null)
        }
      }
    } catch (err) {
      const resolved = err instanceof Error ? err : new Error(String(err))
      setError(resolved)
      onErrorRef.current?.(resolved)
      controllerRef.current = null
      setController(null)
    }
  }, [
    videoRef,
    hasOptions,
    enabled,
    container,
    canvas,
    subUrl,
    idxUrl,
    fileName,
    subContent,
    idxContent,
    workerUrl,
    frameAwareSync,
    backend,
    devicePixelRatioCap,
    offscreenRender,
    streamingLoad,
    rangeRequests,
    maxSubtitleBytes
  ])

  useEffect(() => {
    const nextSettings = optionsRef.current?.displaySettings
    if (nextSettings) {
      controllerRef.current?.setDisplaySettings(nextSettings)
    }
  }, [
    hasDisplaySettings,
    dsScale,
    dsAspectMode,
    dsVerticalOffset,
    dsHorizontalOffset,
    dsHorizontalAlign,
    dsBottomPadding,
    dsSafeArea,
    dsOpacity
  ])

  useEffect(() => {
    if (timeOffset !== undefined && controllerRef.current?.renderer) {
      controllerRef.current.renderer.timeOffset = timeOffset
    }
  }, [timeOffset])

  useEffect(() => {
    if (cacheLimit !== undefined && controllerRef.current?.renderer) {
      controllerRef.current.renderer.setCacheLimit(cacheLimit)
    }
  }, [cacheLimit])

  useEffect(() => {
    const nextPrefetch = optionsRef.current?.prefetchWindow
    if (nextPrefetch !== undefined && controllerRef.current?.renderer) {
      controllerRef.current.renderer.setPrefetchWindow(nextPrefetch)
    }
  }, [hasPrefetchWindow, prefetchBefore, prefetchAfter])

  useEffect(() => {
    if (debug !== undefined && controllerRef.current?.renderer) {
      controllerRef.current.renderer.setDebug(debug)
    }
  }, [debug])

  return { controller, error }
}

/** Props for BitSubOverlay. */
export interface BitSubOverlayProps extends UseBitSubOptions {
  videoRef: RefObject<HTMLVideoElement | null>
  /** Optional class name applied to a zero-size host span for debugging. */
  className?: string
  style?: CSSProperties
}

/**
 * Declarative overlay helper. Renders nothing visible itself — libbitsub attaches
 * its canvas next to the video element. Useful when you want JSX-configured tracks.
 */
export function BitSubOverlay(props: BitSubOverlayProps): ReactElement | null {
  const { videoRef, className, style, ...options } = props
  useBitSub(videoRef, options)

  if (!className && !style) return null
  return <span className={className} style={{ display: 'none', ...style }} aria-hidden='true' />
}

/** Shared attach options and controller types. */
export type { AttachBitSubOptions, BitSubController, BitSubSourceOptions, BitSubRenderer } from './shared'
/** Attach or construct a libbitsub controller. */
export { attachBitSub, createBitSubRenderer } from './shared'
/** Runtime overlay display settings. */
export type { SubtitleDisplaySettings }
