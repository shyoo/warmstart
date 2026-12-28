// Default `npm run dev` entry point for the Tauri 2 desktop shell.
//
// Starts a Vite dev server for `src/renderer/` on an ephemeral loopback port, builds debug Rust
// sidecars incrementally, and launches `cargo tauri dev` pointed at that URL via a temp `--config`
// overlay so tracked `src-tauri/tauri.conf.json` remains unchanged.
//
//   node scripts/dev-tauri.mjs
//   node scripts/dev-tauri.mjs --dry-run

import { spawn, spawnSync } from 'node:child_process'
import { realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import react from '@vitejs/plugin-react'
import { createServer } from 'vite'
import { resolveVersion } from './version.mjs'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = canonicalDir(resolve(SCRIPT_DIR, '..'))
const SIDECAR_BINS = ['warmstart-daemon', 'warmstart-agent', 'warmstart-mcp']

function canonicalDir(dir) {
  try {
    return realpathSync.native(dir)
  } catch {
    return dir
  }
}

/** Build the Tauri dev `--config` overlay JSON object pointing at `devUrl`. */
export function buildDevOverlay(devUrl) {
  return {
    build: {
      devUrl
    }
  }
}

function runCargoBuildSidecars() {
  const args = ['build', ...SIDECAR_BINS.flatMap((bin) => ['-p', bin])]
  console.log(`\n==> workspace debug sidecars: cargo ${args.join(' ')}`)
  const res = spawnSync('cargo', args, { cwd: REPO, stdio: 'inherit' })
  if (res.error) throw res.error
  if (res.signal) throw new Error(`cargo build sidecars was killed by ${res.signal}`)
  if (res.status !== 0) {
    process.exit(res.status ?? 1)
  }
}

async function main() {
  const argv = process.argv.slice(2)
  if (argv.includes('--help') || argv.includes('-h')) {
    console.log('Usage: node scripts/dev-tauri.mjs [--dry-run]')
    return
  }
  if (argv.includes('--dry-run')) {
    console.log(JSON.stringify(buildDevOverlay('http://127.0.0.1:0'), null, 2))
    return
  }

  runCargoBuildSidecars()

  const shared = resolve(REPO, 'src/shared')
  const server = await createServer({
    configFile: false,
    root: resolve(REPO, 'src/renderer'),
    resolve: {
      alias: {
        '@shared': shared,
        '@renderer': resolve(REPO, 'src/renderer/src')
      }
    },
    define: {
      __APP_VERSION__: JSON.stringify(resolveVersion({ cwd: REPO }))
    },
    plugins: [react()],
    server: {
      host: '127.0.0.1',
      port: 0,
      strictPort: false
    }
  })

  await server.listen()
  const address = server.httpServer?.address()
  const port = typeof address === 'object' && address ? address.port : null
  if (!port) {
    await server.close()
    throw new Error('Failed to bind Vite dev server port')
  }
  const devUrl = `http://127.0.0.1:${port}`
  console.log(`renderer dev server listening at ${devUrl}`)

  const overlayPath = join(tmpdir(), `warmstart-tauri-dev-${process.pid}-${Date.now()}.json`)
  writeFileSync(overlayPath, `${JSON.stringify(buildDevOverlay(devUrl), null, 2)}\n`, 'utf8')

  let cleaned = false
  const cleanup = async () => {
    if (cleaned) return
    cleaned = true
    rmSync(overlayPath, { force: true })
    await server.close().catch(() => {})
  }

  const child = spawn('cargo', ['tauri', 'dev', '--config', overlayPath], {
    cwd: REPO,
    stdio: 'inherit'
  })

  const forwardSignal = (signal) => {
    try {
      child.kill(signal)
    } catch {
      // Child already exited.
    }
  }
  process.on('SIGINT', () => forwardSignal('SIGINT'))
  process.on('SIGTERM', () => forwardSignal('SIGTERM'))

  const code = await new Promise((resolveExit) => {
    child.on('error', (err) => {
      console.error(err)
      resolveExit(1)
    })
    child.on('exit', (exitCode, signal) => {
      if (signal) resolveExit(1)
      else resolveExit(exitCode ?? 0)
    })
  })

  await cleanup()
  process.exit(code)
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error(error)
    process.exitCode ||= 1
  })
}
