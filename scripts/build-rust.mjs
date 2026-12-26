import { spawnSync } from 'node:child_process'
import { statSync } from 'node:fs'
import { dirname, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const EXT = process.platform === 'win32' ? '.exe' : ''
const WORKSPACE_BINS = ['warmstart-agent', 'warmstart-mcp', 'warmstart-daemon']

function printUsage() {
  console.log(
    [
      'Usage: node scripts/build-rust.mjs [options]',
      '',
      'Options:',
      '  --release   Build with the release profile (target/release)',
      '  --tauri     Also build/check src-tauri/Cargo.toml',
      '  --check     Run cargo check instead of cargo build',
      '  -h, --help  Show this help message'
    ].join('\n')
  )
}

function parseArgs(argv) {
  let release = false
  let tauri = false
  let check = false

  for (const arg of argv) {
    if (arg === '--release') {
      release = true
    } else if (arg === '--tauri') {
      tauri = true
    } else if (arg === '--check') {
      check = true
    } else if (arg === '-h' || arg === '--help') {
      printUsage()
      process.exit(0)
    } else {
      console.error(`Unknown option: ${arg}`)
      printUsage()
      process.exit(2)
    }
  }

  return { release, tauri, check }
}

function runCargo(args, label) {
  console.log(`\n==> ${label}: cargo ${args.join(' ')}`)
  const result = spawnSync('cargo', args, {
    cwd: REPO,
    stdio: 'inherit'
  })
  if (result.error) {
    console.error(`Failed to run cargo for ${label}: ${result.error.message}`)
    process.exit(1)
  }
  if (result.status !== 0) {
    console.error(`${label} failed with exit code ${result.status ?? 1}`)
    process.exit(result.status ?? 1)
  }
}

function formatMb(bytes) {
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

function printSummary({ release, tauri, check }) {
  const profile = release ? 'release' : 'debug'
  if (check) {
    const targets = [...WORKSPACE_BINS, ...(tauri ? ['warmstart-tauri'] : [])]
    console.log(`\nCheck complete (${profile} profile): ${targets.join(', ')}`)
    return
  }

  const artifacts = WORKSPACE_BINS.map((name) => ({
    name,
    absPath: join(REPO, 'target', profile, `${name}${EXT}`)
  }))
  if (tauri) {
    artifacts.push({
      name: 'warmstart-tauri',
      absPath: join(REPO, 'src-tauri', 'target', profile, `warmstart-tauri${EXT}`)
    })
  }

  const rows = artifacts.map(({ name, absPath }) => {
    const relPath = relative(REPO, absPath).replaceAll('\\', '/')
    try {
      const { size } = statSync(absPath)
      return {
        name,
        relPath,
        bytes: size.toLocaleString('en-US'),
        mb: formatMb(size)
      }
    } catch {
      return {
        name,
        relPath,
        bytes: '(missing)',
        mb: '-'
      }
    }
  })

  const nameW = Math.max('Binary'.length, ...rows.map((r) => r.name.length))
  const pathW = Math.max('Path'.length, ...rows.map((r) => r.relPath.length))
  const bytesW = Math.max('Bytes'.length, ...rows.map((r) => r.bytes.length))
  const mbW = Math.max('Size'.length, ...rows.map((r) => r.mb.length))

  const line = (n, p, b, m) =>
    `${n.padEnd(nameW)}  ${p.padEnd(pathW)}  ${b.padStart(bytesW)}  ${m.padStart(mbW)}`

  console.log(`\nBuilt Rust binaries (${profile}):`)
  console.log(line('Binary', 'Path', 'Bytes', 'Size'))
  console.log(
    `${'-'.repeat(nameW)}  ${'-'.repeat(pathW)}  ${'-'.repeat(bytesW)}  ${'-'.repeat(mbW)}`
  )
  for (const r of rows) {
    console.log(line(r.name, r.relPath, r.bytes, r.mb))
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  const subcommand = opts.check ? 'check' : 'build'
  const profileArgs = opts.release ? ['--release'] : []

  const workspaceArgs = [
    subcommand,
    ...WORKSPACE_BINS.flatMap((bin) => ['-p', bin]),
    ...profileArgs
  ]
  runCargo(workspaceArgs, `workspace ${subcommand}`)

  if (opts.tauri) {
    const tauriArgs = [subcommand, '--manifest-path', 'src-tauri/Cargo.toml', ...profileArgs]
    runCargo(tauriArgs, `src-tauri ${subcommand}`)
  }

  printSummary(opts)
}

main()
