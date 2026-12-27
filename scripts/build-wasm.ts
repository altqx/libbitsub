#!/usr/bin/env bun
/**
 * Builds pkg/: modern WebAssembly build (SIMD128 in release mode) plus a
 * classic no-modules JS glue (`libbitsub.classic.js`) for engines without
 * module workers.
 */
import { $ } from 'bun'
import { copyFileSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const isRelease = process.argv.includes('--release')
const OUT_DIR = 'pkg'

const env = { ...process.env }
if (isRelease) {
  env.RUSTFLAGS = `${env.RUSTFLAGS ? `${env.RUSTFLAGS} ` : ''}-C target-feature=+simd128`
}

const buildMode = isRelease ? ['--release'] : []

await $`wasm-pack build ${buildMode} --target web --out-dir ${OUT_DIR}`.env(env)

const tempDir = mkdtempSync(join(tmpdir(), 'libbitsub-modern-nomod-'))
try {
  await $`wasm-pack build ${buildMode} --no-opt --no-pack --no-typescript --target no-modules --out-dir ${tempDir}`.env(
    env
  )
  copyFileSync(join(tempDir, 'libbitsub.js'), join(OUT_DIR, 'libbitsub.classic.js'))
} finally {
  rmSync(tempDir, { recursive: true, force: true })
}
