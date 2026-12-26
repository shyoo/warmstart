// Tauri 2 sidecar & resource packager.
//
// Keeps tracked `src-tauri/tauri.conf.json` free of compile-time `externalBin` entries so
// `cargo test --manifest-path src-tauri/Cargo.toml` stays green without pre-built sidecars,
// applying version, sidecar binaries, bundled resources, and WebView2 install mode via a
// temporary `--config` overlay instead.
//
//   node scripts/pack-tauri.mjs --dry-run
//   node scripts/pack-tauri.mjs --no-bundle --debug
//   node scripts/pack-tauri.mjs --bundle

import { execFileSync, spawnSync } from 'node:child_process'
import { chmodSync, copyFileSync, existsSync, mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { resolveVersion } from './version.mjs'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const TAURI_DIR = join(REPO, 'src-tauri')
const EXT = process.platform === 'win32' ? '.exe' : ''

export const SIDECAR_BINS = ['warmstart-daemon', 'warmstart-agent', 'warmstart-mcp']
export const RESOURCE_DIRS = ['../costmodels', '../benchmarks']

const SEMVER_RE = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/

/**
 * Convert a version from `scripts/version.mjs` into an MSI-safe Tauri 2 SemVer string.
 *
 * WiX/MSI rejects non-numeric `+build` metadata, non-numeric `-prerelease` identifiers, and
 * numeric build/prerelease values > 65535.
 * `git describe` output like `0.3.18+53.gbd32a5a30` becomes `0.3.18+53` (dropping if > 65535),
 * `0.3.18-rc.1+4.gabc1234` becomes `0.3.18-rc.1`, `0.3.18+dirty` becomes `0.3.18`,
 * and pure numeric build metadata `<= 65535` (e.g. `0.3.18+42`) is preserved.
 */
export function toTauriSemver(rawVersion) {
  const cleaned = String(rawVersion ?? '').trim().replace(/^v/, '')
  const match = SEMVER_RE.exec(cleaned)
  if (!match) {
    throw new Error(`Invalid SemVer version for Tauri: ${JSON.stringify(rawVersion)}`)
  }
  const [, major, minor, patch, prerelease, build] = match
  const isMsiNumericBuild = Boolean(build && /^\d+$/.test(build) && Number(build) <= 65535)
  if (!prerelease && build) {
    if (isMsiNumericBuild) {
      return `${major}.${minor}.${patch}+${build}`
    }
    const parts = build.split('.')
    if (/^\d+$/.test(parts[0])) {
      const count = Number(parts[0])
      if (count <= 65535) {
        return `${major}.${minor}.${patch}+${count}`
      }
    }
    return `${major}.${minor}.${patch}`
  }
  if (prerelease && build && !isMsiNumericBuild) {
    return `${major}.${minor}.${patch}-${prerelease}`
  }
  return cleaned
}

function hasNonNumericPrerelease(version) {
  const match = SEMVER_RE.exec(String(version ?? ''))
  const prerelease = match?.[4]
  return Boolean(prerelease && !/^\d+$/.test(prerelease))
}

/** Detect the host Rust target triple via `rustc -vV`. */
export function detectHostTriple() {
  const out = execFileSync('rustc', ['-vV'], {
    cwd: REPO,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe']
  })
  const match = /^host:\s*(\S+)/m.exec(out)
  if (!match) {
    throw new Error(`Could not determine host target triple from rustc -vV:\n${out}`)
  }
  return match[1]
}

/** Build the Tauri 2 `--config` overlay JSON object. */
export function buildOverlayConfig(version) {
  return {
    version,
    bundle: {
      externalBin: SIDECAR_BINS.map((name) => `binaries/${name}`),
      resources: [...RESOURCE_DIRS],
      windows: {
        webviewInstallMode: {
          type: 'embedBootstrapper'
        }
      }
    }
  }
}

function printUsage() {
  console.log(
    [
      'Usage: node scripts/pack-tauri.mjs [options]',
      '',
      'Options:',
      '  --debug      Build sidecars and Tauri with the debug profile (default: release)',
      '  --no-bundle  Build sidecars, stage target-triple binaries, and build src-tauri without bundling',
      '  --bundle     Stage sidecars and run `cargo tauri build --config <overlay>` (default)',
      '  --dry-run    Print the resolved JSON overlay config and exit without building or writing files',
      '  -h, --help   Show this help message'
    ].join('\n')
  )
}

function parseArgs(argv) {
  let debug = false
  let noBundle = false
  let bundle = false
  let dryRun = false

  for (const arg of argv) {
    if (arg === '--debug') {
      debug = true
    } else if (arg === '--no-bundle') {
      noBundle = true
    } else if (arg === '--bundle') {
      bundle = true
    } else if (arg === '--dry-run') {
      dryRun = true
    } else if (arg === '-h' || arg === '--help') {
      printUsage()
      process.exit(0)
    } else {
      console.error(`Unknown option: ${arg}`)
      printUsage()
      process.exit(2)
    }
  }

  if (noBundle && bundle) {
    console.error('Cannot combine --no-bundle and --bundle.')
    process.exit(2)
  }

  return { debug, noBundle, bundle: bundle || (!noBundle && !dryRun), dryRun }
}

function runCmd(command, args, label, cwd = REPO) {
  console.log(`\n==> ${label}: ${command} ${args.join(' ')}`)
  const result = spawnSync(command, args, { cwd, stdio: 'inherit' })
  if (result.error) throw result.error
  if (result.signal) throw new Error(`${label} was killed by ${result.signal}`)
  if (result.status !== 0) {
    process.exitCode = result.status ?? 1
    throw new Error(`${label} failed with exit code ${process.exitCode}`)
  }
}

function buildSidecars({ debug }) {
  const args = [
    'build',
    ...SIDECAR_BINS.flatMap((bin) => ['-p', bin]),
    ...(debug ? [] : ['--release'])
  ]
  runCmd('cargo', args, `workspace sidecars (${debug ? 'debug' : 'release'})`)
}

function stageSidecars({ debug, triple }) {
  const profile = debug ? 'debug' : 'release'
  const binDir = join(TAURI_DIR, 'binaries')
  mkdirSync(binDir, { recursive: true })

  for (const name of SIDECAR_BINS) {
    const src = join(REPO, 'target', profile, `${name}${EXT}`)
    if (!existsSync(src)) {
      throw new Error(`Expected built sidecar at ${src} before staging`)
    }
    const dst = join(binDir, `${name}-${triple}${EXT}`)
    copyFileSync(src, dst)
    if (process.platform !== 'win32') {
      chmodSync(dst, 0o755)
    }
    console.log(`staged sidecar: ${dst}`)
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  const rawVersion = resolveVersion({ cwd: REPO })
  const version = toTauriSemver(rawVersion)
  const overlay = buildOverlayConfig(version)

  if (opts.dryRun) {
    console.log(JSON.stringify(overlay, null, 2))
    return
  }

  const triple = detectHostTriple()
  console.log(`packaging warmstart ${version} (raw: ${rawVersion}, triple: ${triple})`)

  buildSidecars({ debug: opts.debug })
  stageSidecars({ debug: opts.debug, triple })

  if (opts.noBundle) {
    const args = ['build', '--manifest-path', 'src-tauri/Cargo.toml', ...(opts.debug ? [] : ['--release'])]
    runCmd('cargo', args, `src-tauri build (${opts.debug ? 'debug' : 'release'})`)
    return
  }

  const overlayPath = join(tmpdir(), `warmstart-tauri-overlay-${process.pid}-${Date.now()}.json`)
  try {
    writeFileSync(overlayPath, `${JSON.stringify(overlay, null, 2)}\n`, 'utf8')
    const bundleArgs =
      process.platform === 'win32' && hasNonNumericPrerelease(version)
        ? ['--bundles', 'nsis']
        : []
    const args = ['tauri', 'build', '--config', overlayPath, ...bundleArgs, ...(opts.debug ? ['--debug'] : [])]
    runCmd('cargo', args, `cargo tauri build (${opts.debug ? 'debug' : 'release'})`)
  } finally {
    rmSync(overlayPath, { force: true })
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    main()
  } catch (error) {
    console.error(error)
    process.exitCode ||= 1
  }
}
