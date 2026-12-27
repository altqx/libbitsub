import {
  createAutoSubtitleRenderer,
  type AutoVideoSubtitleOptions,
  type DvbRenderer,
  type PgsRenderer,
  type SubtitleDisplaySettings,
  type SubtitleRendererStats,
  type VobSubRenderer
} from '../wrapper'

/** High-level renderer produced by integrations. */
export type BitSubRenderer = PgsRenderer | VobSubRenderer | DvbRenderer

/** Subtitle source + renderer options without a bound video element. */
export type BitSubSourceOptions = Omit<AutoVideoSubtitleOptions, 'video'>

/** Handle returned by player adapters. */
export interface BitSubController {
  /** Active renderer, or null when no track is loaded. */
  readonly renderer: BitSubRenderer | null
  /** Currently bound video element. */
  readonly video: HTMLVideoElement | null
  /** Load or replace the active subtitle track. */
  load(source: BitSubSourceOptions): BitSubRenderer
  /** Remove the active track without disposing the controller. */
  clear(): void
  /** Tear down the renderer and release the controller. */
  dispose(): void
  /** Whether {@link dispose} has already been called. */
  readonly disposed: boolean
  getDisplaySettings(): SubtitleDisplaySettings | null
  setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void
  resetDisplaySettings(): void
  getStats(): SubtitleRendererStats | null
  /** Rebind to another video element, keeping the last source when present. */
  setVideo(video: HTMLVideoElement | null): void
}

/** Options for attachBitSub(). */
export interface AttachBitSubOptions extends BitSubSourceOptions {
  /** When false, skip the initial load even if source fields are present. Default true. */
  autoLoad?: boolean
}

function hasSubtitleSource(source: BitSubSourceOptions | undefined): boolean {
  if (!source) return false
  return Boolean(source.subUrl || source.subContent || source.idxUrl || source.idxContent || source.fileName)
}

function assertVideo(video: HTMLVideoElement | null | undefined): HTMLVideoElement {
  if (!video) {
    throw new Error('libbitsub integration requires an HTMLVideoElement')
  }
  return video
}

function mergeDisplaySettings(
  base: Partial<SubtitleDisplaySettings> | undefined,
  patch: Partial<SubtitleDisplaySettings>
): Partial<SubtitleDisplaySettings> {
  const merged: Partial<SubtitleDisplaySettings> = base ? { ...base } : {}
  if (patch.scale !== undefined) merged.scale = patch.scale
  if (patch.aspectMode !== undefined) merged.aspectMode = patch.aspectMode
  if (patch.verticalOffset !== undefined) merged.verticalOffset = patch.verticalOffset
  if (patch.horizontalOffset !== undefined) merged.horizontalOffset = patch.horizontalOffset
  if (patch.horizontalAlign !== undefined) merged.horizontalAlign = patch.horizontalAlign
  if (patch.bottomPadding !== undefined) merged.bottomPadding = patch.bottomPadding
  if (patch.safeArea !== undefined) merged.safeArea = patch.safeArea
  if (patch.opacity !== undefined) merged.opacity = patch.opacity
  return merged
}

/**
 * Attach a disposable controller to a video element, or pass `null` to defer binding until {@link BitSubController.setVideo}.
 * Call {@link BitSubController.load} to start a track, or pass source fields to auto-load once a video is bound.
 */
export function attachBitSub(video: HTMLVideoElement | null, options: AttachBitSubOptions = {}): BitSubController {
  const { autoLoad = true, ...initialSource } = options
  let disposed = false
  let boundVideo: HTMLVideoElement | null = video
  let renderer: BitSubRenderer | null = null
  let activeSource: BitSubSourceOptions | null =
    autoLoad && hasSubtitleSource(initialSource)
      ? initialSource.displaySettings
        ? { ...initialSource, displaySettings: { ...initialSource.displaySettings } }
        : { ...initialSource }
      : null
  let pendingDisplaySettings: Partial<SubtitleDisplaySettings> | undefined =
    activeSource === null && initialSource.displaySettings ? { ...initialSource.displaySettings } : undefined

  const clearRenderer = (): void => {
    if (!renderer) return
    renderer.dispose()
    renderer = null
  }

  const materializeRenderer = (targetVideo: HTMLVideoElement, source: BitSubSourceOptions): BitSubRenderer => {
    clearRenderer()
    renderer = createAutoSubtitleRenderer({
      ...source,
      video: targetVideo
    })
    return renderer
  }

  const controller: BitSubController = {
    get renderer() {
      return renderer
    },
    get video() {
      return boundVideo
    },
    get disposed() {
      return disposed
    },
    load(source: BitSubSourceOptions): BitSubRenderer {
      if (disposed) {
        throw new Error('BitSubController has been disposed')
      }
      const activeVideo = assertVideo(boundVideo)
      if (!hasSubtitleSource(source)) {
        throw new Error('BitSubController.load requires subUrl, subContent, or a detectable fileName')
      }

      const nextDisplaySettings = source.displaySettings
        ? pendingDisplaySettings
          ? mergeDisplaySettings(pendingDisplaySettings, source.displaySettings)
          : { ...source.displaySettings }
        : pendingDisplaySettings
          ? { ...pendingDisplaySettings }
          : undefined
      pendingDisplaySettings = undefined
      activeSource =
        nextDisplaySettings !== undefined ? { ...source, displaySettings: nextDisplaySettings } : { ...source }
      return materializeRenderer(activeVideo, activeSource)
    },
    clear(): void {
      if (disposed) return
      clearRenderer()
      activeSource = null
    },
    dispose(): void {
      if (disposed) return
      disposed = true
      clearRenderer()
      activeSource = null
      pendingDisplaySettings = undefined
      boundVideo = null
    },
    getDisplaySettings(): SubtitleDisplaySettings | null {
      return renderer?.getDisplaySettings() ?? null
    },
    setDisplaySettings(settings: Partial<SubtitleDisplaySettings>): void {
      if (disposed) return
      if (renderer) {
        renderer.setDisplaySettings(settings)
        if (activeSource) {
          activeSource = {
            ...activeSource,
            displaySettings: { ...renderer.getDisplaySettings() }
          }
        }
        return
      }
      if (activeSource) {
        activeSource = {
          ...activeSource,
          displaySettings: mergeDisplaySettings(activeSource.displaySettings, settings)
        }
        return
      }
      pendingDisplaySettings = mergeDisplaySettings(pendingDisplaySettings, settings)
    },
    resetDisplaySettings(): void {
      if (disposed) return
      renderer?.resetDisplaySettings()
      if (activeSource) {
        const { displaySettings: _discarded, ...rest } = activeSource
        activeSource = rest
      }
      pendingDisplaySettings = undefined
    },
    getStats(): SubtitleRendererStats | null {
      return renderer?.getStats() ?? null
    },
    setVideo(nextVideo: HTMLVideoElement | null): void {
      if (disposed) {
        throw new Error('BitSubController has been disposed')
      }

      if (nextVideo === boundVideo) {
        return
      }

      clearRenderer()
      boundVideo = nextVideo

      if (nextVideo && activeSource) {
        materializeRenderer(nextVideo, activeSource)
      }
    }
  }

  if (boundVideo && activeSource) {
    materializeRenderer(boundVideo, activeSource)
  }

  return controller
}

/** Convenience one-shot helper used by thin player wrappers. */
export function createBitSubRenderer(video: HTMLVideoElement, source: BitSubSourceOptions): BitSubRenderer {
  return createAutoSubtitleRenderer({
    ...source,
    video: assertVideo(video)
  })
}
