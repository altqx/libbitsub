/**
 * Optional player integrations for libbitsub.
 *
 * Prefer deep imports (`libbitsub/videojs`, `libbitsub/shaka`, `libbitsub/hlsjs`,
 * `libbitsub/react`) so unused adapters stay out of your bundle. React bindings
 * (`useBitSub`, `BitSubOverlay`) live under `libbitsub/react` so this barrel
 * remains free of peer dependencies.
 *
 * @module
 */

export {
  attachBitSub,
  createBitSubRenderer,
  type AttachBitSubOptions,
  type BitSubController,
  type BitSubRenderer,
  type BitSubSourceOptions
} from './shared'

export {
  registerBitSubPlugin,
  type BitSubVideoJsApi,
  type BitSubVideoJsOptions,
  type VideoJsBitSubPlayer,
  type VideoJsLike,
  type VideoJsPlayerLike
} from './videojs'

export { attachBitSubToShaka, type BitSubShakaHandle, type BitSubShakaOptions, type ShakaPlayerLike } from './shaka'

export { attachBitSubToHls, type BitSubHlsHandle, type BitSubHlsOptions, type HlsLike } from './hlsjs'
