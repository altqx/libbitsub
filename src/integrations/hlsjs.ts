/**
 * Optional hls.js adapter for libbitsub bitmap subtitles.
 *
 * hls.js handles HLS media and WebVTT/IMSC text tracks; use this helper for
 * external PGS/VobSub/MKS bitmap overlays on the same media element.
 *
 * @module
 *
 * @example
 * ```ts
 * import Hls from 'hls.js'
 * import { attachBitSubToHls } from 'libbitsub/hlsjs'
 *
 * const hls = new Hls()
 * hls.loadSource(playlistUrl)
 * hls.attachMedia(video)
 * const bitsub = attachBitSubToHls(hls, { subUrl: '/subs/movie.sup' })
 * // later
 * bitsub.dispose()
 * ```
 */

import { attachBitSub, type AttachBitSubOptions, type BitSubController } from './shared'

/** Minimal hls.js surface used by the adapter. */
export interface HlsLike {
  media: HTMLMediaElement | null
  on?(event: string, listener: (...args: unknown[]) => void): void
  off?(event: string, listener: (...args: unknown[]) => void): void
  /** hls.js Events map — optional so callers can pass event name strings. */
  Events?: {
    MEDIA_ATTACHED?: string
    MEDIA_DETACHED?: string
    DESTROYING?: string
  }
}

/** Options for attachBitSubToHls(). */
export type BitSubHlsOptions = AttachBitSubOptions

/** Handle returned by attachBitSubToHls(). */
export interface BitSubHlsHandle extends BitSubController {
  /** Underlying hls.js instance. */
  readonly hls: HlsLike
}

function eventName(hls: HlsLike, key: 'MEDIA_ATTACHED' | 'MEDIA_DETACHED' | 'DESTROYING', fallback: string): string {
  return hls.Events?.[key] ?? fallback
}

function assertHlsVideo(media: HTMLMediaElement | null): HTMLVideoElement | null {
  if (!media) return null
  if (!(media instanceof HTMLVideoElement)) {
    throw new Error('libbitsub hls.js adapter requires hls.media to be an HTMLVideoElement')
  }
  return media
}

/**
 * Attach libbitsub to an hls.js instance.
 * Binds to `hls.media` and re-attaches on MEDIA_ATTACHED when event APIs exist.
 */
export function attachBitSubToHls(hls: HlsLike, options: BitSubHlsOptions = {}): BitSubHlsHandle {
  const controller = attachBitSub(assertHlsVideo(hls.media), options)

  const bindMedia = (media: HTMLMediaElement | null): void => {
    if (controller.disposed) return
    controller.setVideo(assertHlsVideo(media))
  }

  const onMediaAttached = (): void => bindMedia(hls.media)
  const onMediaDetached = (): void => {
    if (!controller.disposed) controller.setVideo(null)
  }
  const onDestroying = (): void => dispose()

  const mediaAttached = eventName(hls, 'MEDIA_ATTACHED', 'hlsMediaAttached')
  const mediaDetached = eventName(hls, 'MEDIA_DETACHED', 'hlsMediaDetached')
  const destroying = eventName(hls, 'DESTROYING', 'hlsDestroying')

  hls.on?.(mediaAttached, onMediaAttached)
  hls.on?.(mediaDetached, onMediaDetached)
  hls.on?.(destroying, onDestroying)

  const dispose = (): void => {
    hls.off?.(mediaAttached, onMediaAttached)
    hls.off?.(mediaDetached, onMediaDetached)
    hls.off?.(destroying, onDestroying)
    controller.dispose()
  }

  return {
    hls,
    get renderer() {
      return controller.renderer
    },
    get video() {
      return controller.video
    },
    get disposed() {
      return controller.disposed
    },
    load: (source) => {
      if (controller.disposed) {
        throw new Error('BitSubController has been disposed')
      }
      const media = hls.media
      if (media instanceof HTMLVideoElement) {
        if (controller.video !== media) {
          controller.clear()
          controller.setVideo(media)
        }
      } else if (!controller.video) {
        throw new Error('libbitsub hls.js adapter: call hls.attachMedia(video) before load()')
      }
      return controller.load(source)
    },
    clear: () => controller.clear(),
    dispose,
    getDisplaySettings: () => controller.getDisplaySettings(),
    setDisplaySettings: (settings) => controller.setDisplaySettings(settings),
    resetDisplaySettings: () => controller.resetDisplaySettings(),
    getStats: () => controller.getStats(),
    setVideo: (video) => controller.setVideo(video)
  }
}

export type { AttachBitSubOptions, BitSubController, BitSubSourceOptions, BitSubRenderer } from './shared'
export { attachBitSub, createBitSubRenderer } from './shared'
