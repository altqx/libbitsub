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

const DEFAULT_DISPLAY_SETTINGS: SubtitleDisplaySettings = {
  scale: 1.0,
  aspectMode: 'stretch',
  verticalOffset: 0,
  horizontalOffset: 0,
  horizontalAlign: 'center',
  bottomPadding: 0,
  safeArea: 0,
  opacity: 1.0
}

interface ControlledRuntimeProps {
  displaySettings: Partial<SubtitleDisplaySettings> | undefined
  timeOffset: number | undefined
  cacheLimit: number | undefined
  prefetchWindow: UseBitSubOptions['prefetchWindow']
  debug: boolean | undefined
}

function snapshotControlledProps(options?: UseBitSubOptions | null): ControlledRuntimeProps {
  return {
    displaySettings: options?.displaySettings ? { ...options.displaySettings } : undefined,
    timeOffset: options?.timeOffset,
    cacheLimit: options?.cacheLimit,
    prefetchWindow: options?.prefetchWindow ? { ...options.prefetchWindow } : undefined,
    debug: options?.debug
  }
}

function buildDisplaySettingsPatch(
  prev: Partial<SubtitleDisplaySettings> | undefined,
  next: Partial<SubtitleDisplaySettings>
): Partial<SubtitleDisplaySettings> {
  if (!prev) return next

  const patch: Partial<SubtitleDisplaySettings> = { ...next }
  if (prev.scale !== undefined && next.scale === undefined) patch.scale = DEFAULT_DISPLAY_SETTINGS.scale
  if (prev.aspectMode !== undefined && next.aspectMode === undefined) {
    patch.aspectMode = DEFAULT_DISPLAY_SETTINGS.aspectMode
  }
  if (prev.verticalOffset !== undefined && next.verticalOffset === undefined) {
    patch.verticalOffset = DEFAULT_DISPLAY_SETTINGS.verticalOffset
  }
  if (prev.horizontalOffset !== undefined && next.horizontalOffset === undefined) {
    patch.horizontalOffset = DEFAULT_DISPLAY_SETTINGS.horizontalOffset
  }
  if (prev.horizontalAlign !== undefined && next.horizontalAlign === undefined) {
    patch.horizontalAlign = DEFAULT_DISPLAY_SETTINGS.horizontalAlign
  }
  if (prev.bottomPadding !== undefined && next.bottomPadding === undefined) {
    patch.bottomPadding = DEFAULT_DISPLAY_SETTINGS.bottomPadding
  }
  if (prev.safeArea !== undefined && next.safeArea === undefined) patch.safeArea = DEFAULT_DISPLAY_SETTINGS.safeArea
  if (prev.opacity !== undefined && next.opacity === undefined) patch.opacity = DEFAULT_DISPLAY_SETTINGS.opacity
  return patch
}

function syncControlledProp<Target, Value>(
  target: Target | null | undefined,
  prev: Value | undefined,
  next: Value | undefined,
  apply: (target: Target, value: Value, prev: Value | undefined) => void,
  reset: (target: Target) => void
): Value | undefined {
  if (!target) return next
  if (next !== undefined) {
    apply(target, next, prev)
  } else if (prev !== undefined) {
    reset(target)
  }
  return next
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
  const onWebGPUFallbackRef = useRef<(() => void) | undefined>(undefined)
  const onWebGL2FallbackRef = useRef<(() => void) | undefined>(undefined)

  onEventRef.current = options?.onEvent
  onWarningRef.current = options?.onWarning
  onErrorRef.current = options?.onError
  onLoadingRef.current = options?.onLoading
  onLoadedRef.current = options?.onLoaded
  onWebGPUFallbackRef.current = options?.onWebGPUFallback
  onWebGL2FallbackRef.current = options?.onWebGL2Fallback

  const controlledPropsRef = useRef<ControlledRuntimeProps>(snapshotControlledProps())

  const hasOptions = options !== null
  const enabled = options?.enabled !== false
  const container = options?.container
  const canvas = options?.canvas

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
      onWebGPUFallback: _onWebGPUFallback,
      onWebGL2Fallback: _onWebGL2Fallback,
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
      onLoaded: () => onLoadedRef.current?.(),
      onWebGPUFallback: () => onWebGPUFallbackRef.current?.(),
      onWebGL2Fallback: () => onWebGL2FallbackRef.current?.()
    }

    try {
      const next = attachBitSub(video, attachOptions)
      controllerRef.current = next
      setController(next)
      controlledPropsRef.current = snapshotControlledProps(currentOptions)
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
    controlledPropsRef.current.displaySettings = syncControlledProp(
      controllerRef.current,
      controlledPropsRef.current.displaySettings,
      nextSettings ? { ...nextSettings } : undefined,
      (ctrl, next, prev) => ctrl.setDisplaySettings(buildDisplaySettingsPatch(prev, next)),
      (ctrl) => ctrl.resetDisplaySettings()
    )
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
    controlledPropsRef.current.timeOffset = syncControlledProp(
      controllerRef.current?.renderer,
      controlledPropsRef.current.timeOffset,
      timeOffset,
      (renderer, next) => {
        renderer.timeOffset = next
      },
      (renderer) => {
        renderer.timeOffset = 0
      }
    )
  }, [timeOffset])

  useEffect(() => {
    controlledPropsRef.current.cacheLimit = syncControlledProp(
      controllerRef.current?.renderer,
      controlledPropsRef.current.cacheLimit,
      cacheLimit,
      (renderer, next) => renderer.setCacheLimit(next),
      (renderer) => renderer.setCacheLimit(24)
    )
  }, [cacheLimit])

  useEffect(() => {
    const nextPrefetch = optionsRef.current?.prefetchWindow
    controlledPropsRef.current.prefetchWindow = syncControlledProp(
      controllerRef.current?.renderer,
      controlledPropsRef.current.prefetchWindow,
      nextPrefetch ? { ...nextPrefetch } : undefined,
      (renderer, next) => renderer.setPrefetchWindow(next),
      (renderer) => renderer.setPrefetchWindow(undefined)
    )
  }, [hasPrefetchWindow, prefetchBefore, prefetchAfter])

  useEffect(() => {
    controlledPropsRef.current.debug = syncControlledProp(
      controllerRef.current?.renderer,
      controlledPropsRef.current.debug,
      debug,
      (renderer, next) => renderer.setDebug(next),
      (renderer) => renderer.setDebug(false)
    )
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

export type { AttachBitSubOptions, BitSubController, BitSubSourceOptions, BitSubRenderer } from './shared'
export { attachBitSub, createBitSubRenderer } from './shared'
export type { SubtitleDisplaySettings }
