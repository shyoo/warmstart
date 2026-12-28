import { resolve } from 'node:path'
import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'
import { resolveVersion } from './scripts/version.mjs'

const root = import.meta.dirname

export default defineConfig({
  root: resolve(root, 'src/renderer'),
  plugins: [react()],
  resolve: {
    alias: {
      '@shared': resolve(root, 'src/shared'),
      '@renderer': resolve(root, 'src/renderer/src')
    }
  },
  define: { __APP_VERSION__: JSON.stringify(resolveVersion({ cwd: root })) },
  build: {
    outDir: resolve(root, 'out/renderer'),
    emptyOutDir: true
  }
})
