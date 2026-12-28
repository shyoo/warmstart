import { realpathSync } from 'node:fs'
import { resolve } from 'node:path'
import { defineConfig, externalizeDepsPlugin } from 'electron-vite'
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
// The version is a git fact, not a file's (`scripts/version.mjs`); every bundle reads this constant.
const define = { __APP_VERSION__: JSON.stringify(resolveVersion()) }

export default defineConfig({
  main: {
    plugins: [externalizeDepsPlugin()],
    resolve: { alias: { '@shared': shared } },
    define,
    build: {
      rollupOptions: {
        // Two Node entry points. orchestratord is a separate long-lived process, launched with
        // ELECTRON_RUN_AS_NODE so a packaged build needs no system Node - and so its native modules
        // match the ABI the app already ships.
        input: {
          index: resolve(root, 'src/main/index.ts'),
          orchestratord: resolve(root, 'src/daemon/index.ts'),
          // Spawned by the agent CLI, not by us - it is the target of --permission-prompt-tool.
          'agentyard-mcp': resolve(root, 'src/mcp/index.ts'),
          // Run by an agent whose CLI has no MCP, through a shim on its PATH - the same worker tools.
          'warmstart-agent': resolve(root, 'src/agentcli/index.ts'),
          // Spawned by the local-llm adapter to bridge to OpenAI-compatible HTTP endpoints.
          'local-llm-bridge': resolve(root, 'src/daemon/adapters/local-llm-bridge.ts')
        },
        output: { entryFileNames: '[name].js' }
      }
    }
  },
  preload: {
    plugins: [externalizeDepsPlugin()],
    resolve: { alias: { '@shared': shared } },
    // A sandboxed preload must be CommonJS - Electron does not support ESM there, and with
    // "type": "module" in package.json the extension has to be .cjs to be read as CJS.
    // Dropping `sandbox: true` would also "fix" this and is not worth it.
    build: {
      rollupOptions: {
        output: { format: 'cjs', entryFileNames: 'index.cjs' }
      }
    }
  },
  renderer: {
    root: resolve(root, 'src/renderer'),
    build: {
      outDir: resolve(root, 'out/renderer'),
      emptyOutDir: true,
      rollupOptions: { input: resolve(root, 'src/renderer/index.html') }
    },
    resolve: { alias: { '@shared': shared, '@renderer': resolve(root, 'src/renderer/src') } },
    define,
    plugins: [react()]
  }
})
