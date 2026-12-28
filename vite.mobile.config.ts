import { realpathSync } from 'node:fs'
import { resolve } from 'node:path'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import { resolveVersion } from './scripts/version.mjs'

function canonicalDir(dir: string): string {
  try {
    return realpathSync.native(dir)
  } catch {
    return dir
  }
}

const root = canonicalDir(process.cwd())
const shared = resolve(root, 'src/shared')

// The Rust daemon serves this static bundle when remote access is enabled.
export default defineConfig({
  root: resolve(root, 'src/mobile'),
  base: './',
  build: {
    outDir: resolve(root, 'out/mobile'),
    emptyOutDir: true,
    rollupOptions: { input: resolve(root, 'src/mobile/index.html') }
  },
  resolve: { alias: { '@shared': shared, '@renderer': resolve(root, 'src/renderer/src') } },
  plugins: [react()],
  define: { __APP_VERSION__: JSON.stringify(resolveVersion()) },
  publicDir: resolve(root, 'src/mobile/public')
})
