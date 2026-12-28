// Tauri 2 sidecar & resource packager (the default Warmstart desktop packager).
//
// Keeps tracked `src-tauri/tauri.conf.json` free of compile-time `externalBin` entries so
// `cargo test --manifest-path src-tauri/Cargo.toml` stays green without pre-built sidecars,
// applying version, sidecar binaries, bundled resources, and WebView2 install mode via a
// temporary `--config` overlay instead.
//
//   node scripts/pack-tauri.mjs --dry-run
//   node scripts/pack-tauri.mjs --no-bundle --debug
//   node scripts/pack-tauri.mjs --no-bundle --debug --run
//   node scripts/pack-tauri.mjs --win
//   node scripts/pack-tauri.mjs --mac [--target <triple>] [--notarize]
//   node scripts/pack-tauri.mjs --linux

import { execFileSync, spawnSync } from 'node:child_process'
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { resolveVersion } from './version.mjs'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const TAURI_DIR = join(REPO, 'src-tauri')
const RELEASE_DIR = join(REPO, 'release')

export const SIDECAR_BINS = ['warmstart-daemon', 'warmstart-agent', 'warmstart-mcp']
export const RESOURCE_MAP = {
  '../costmodels': 'costmodels',
  '../benchmarks': 'benchmarks',
  '../out/mobile': 'mobile'
}

const SEMVER_RE = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/
const MAC_NOTARIZE_ENV_VARS = [
  'APPLE_ID',
  'APPLE_PASSWORD',
  'APPLE_TEAM_ID',
  'APPLE_API_KEY',
  'APPLE_API_ISSUER',
  'APPLE_API_KEY_PATH'
]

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

/** Map a Rust target triple to the repository's canonical architecture token. */
export function targetArchFromTriple(triple) {
  const value = String(triple ?? '').trim()
  if (value.startsWith('aarch64-')) return 'arm64'
  if (value.startsWith('x86_64-')) return 'x64'
  return value.split('-')[0] || value
}

/** Map a Rust target triple to the repository's canonical platform token. */
export function platformTokenFromTriple(triple) {
  const value = String(triple ?? '').trim()
  if (value.includes('-windows-')) return 'win'
  if (value.includes('-apple-darwin')) return 'mac'
  if (value.includes('-linux-')) return 'linux'
  return null
}

/** Build the canonical installer filename matching `src/main/updates.ts` and `src-tauri/src/updates.rs`. */
export function canonicalInstallerName({ rawVersion, platformToken, arch, ext }) {
  const version = String(rawVersion ?? '').trim().replace(/^v/, '')
  const cleanExt = String(ext ?? '').replace(/^\./, '')
  return `warmstart-${version}-${platformToken}-${arch}.${cleanExt}`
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
      resources: { ...RESOURCE_MAP },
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
      '  --debug            Build sidecars and Tauri with the debug profile (default: release)',
      '  --no-bundle        Build sidecars, stage target-triple binaries, and build src-tauri without bundling',
      '  --bundle           Stage sidecars and run `cargo tauri build --config <overlay>` (default)',
      '  --run              With --no-bundle, launch the built warmstart-tauri binary after building',
      '  --win              Target Windows (must run on win32)',
      '  --mac              Target macOS (must run on darwin)',
      '  --linux            Target Linux (must run on linux)',
      '  --target <triple>  Build for an explicit Rust target triple (default: host triple)',
      '  --bundles <list>   Explicit Tauri bundle types (e.g. app, dmg, nsis, nsis,msi, appimage,deb)',
      '  --notarize         Enable macOS notarization using APPLE_* environment variables',
      '  --dry-run          Print the resolved JSON overlay config and exit without building or writing files',
      '  -h, --help         Show this help message'
    ].join('\n')
  )
}

function parseArgs(argv) {
  let debug = false
  let noBundle = false
  let bundle = false
  let dryRun = false
  let run = false
  let platformFilter = null
  let target = null
  let bundles = null
  let notarize = false

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--debug') {
      debug = true
    } else if (arg === '--no-bundle') {
      noBundle = true
    } else if (arg === '--bundle') {
      bundle = true
    } else if (arg === '--dry-run') {
      dryRun = true
    } else if (arg === '--run') {
      run = true
    } else if (arg === '--win') {
      platformFilter = 'win32'
    } else if (arg === '--mac') {
      platformFilter = 'darwin'
    } else if (arg === '--linux') {
      platformFilter = 'linux'
    } else if (arg === '--target') {
      const next = argv[++i]
      if (!next || next.startsWith('-')) {
        console.error('Missing value for --target')
        process.exit(2)
      }
      target = next
    } else if (arg.startsWith('--target=')) {
      target = arg.slice('--target='.length)
      if (!target) {
        console.error('Missing value for --target=')
        process.exit(2)
      }
    } else if (arg === '--bundles') {
      const next = argv[++i]
      if (!next || next.startsWith('-')) {
        console.error('Missing value for --bundles')
        process.exit(2)
      }
      bundles = next
    } else if (arg.startsWith('--bundles=')) {
      bundles = arg.slice('--bundles='.length)
      if (!bundles) {
        console.error('Missing value for --bundles=')
        process.exit(2)
      }
    } else if (arg === '--notarize') {
      notarize = true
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
  if (run && !noBundle) {
    console.error('--run requires --no-bundle.')
    process.exit(2)
  }
  if (platformFilter && platformFilter !== process.platform) {
    console.error(`Requested platform ${platformFilter} does not match host ${process.platform}.`)
    process.exit(2)
  }

  return {
    debug,
    noBundle,
    bundle: bundle || (!noBundle && !dryRun),
    dryRun,
    run,
    platformFilter,
    target,
    bundles,
    notarize
  }
}

function runCmd(command, args, label, cwd = REPO, env = process.env) {
  console.log(`\n==> ${label}: ${command} ${args.join(' ')}`)
  const result = spawnSync(command, args, { cwd, env, stdio: 'inherit' })
  if (result.error) throw result.error
  if (result.signal) throw new Error(`${label} was killed by ${result.signal}`)
  if (result.status !== 0) {
    process.exitCode = result.status ?? 1
    throw new Error(`${label} failed with exit code ${process.exitCode}`)
  }
}

function assertFrontendBuilt({ requireMobile }) {
  const rendererIndex = join(REPO, 'out', 'renderer', 'index.html')
  if (!existsSync(rendererIndex)) {
    throw new Error(`Missing ${rendererIndex}. Run \`npm run build\` first.`)
  }
  if (requireMobile) {
    const mobileIndex = join(REPO, 'out', 'mobile', 'index.html')
    if (!existsSync(mobileIndex)) {
      throw new Error(`Missing ${mobileIndex}. Run \`npm run build\` first.`)
    }
  }
}

function extForTriple(triple) {
  return triple.includes('-windows-') ? '.exe' : ''
}

function buildSidecars({ debug, triple, useExplicitTarget }) {
  const args = [
    'build',
    ...SIDECAR_BINS.flatMap((bin) => ['-p', bin]),
    ...(useExplicitTarget ? ['--target', triple] : []),
    ...(debug ? [] : ['--release'])
  ]
  runCmd('cargo', args, `workspace sidecars (${debug ? 'debug' : 'release'}, ${triple})`)
}

function sidecarSourceDir({ debug, triple, useExplicitTarget }) {
  const profile = debug ? 'debug' : 'release'
  return useExplicitTarget
    ? join(REPO, 'target', triple, profile)
    : join(REPO, 'target', profile)
}

function tauriTargetDir({ debug, triple, useExplicitTarget }) {
  const profile = debug ? 'debug' : 'release'
  return useExplicitTarget
    ? join(TAURI_DIR, 'target', triple, profile)
    : join(TAURI_DIR, 'target', profile)
}

function stageSidecars({ debug, triple, useExplicitTarget }) {
  const ext = extForTriple(triple)
  const srcDir = sidecarSourceDir({ debug, triple, useExplicitTarget })
  const binDir = join(TAURI_DIR, 'binaries')
  mkdirSync(binDir, { recursive: true })

  for (const name of SIDECAR_BINS) {
    const src = join(srcDir, `${name}${ext}`)
    if (!existsSync(src)) {
      throw new Error(`Expected built sidecar at ${src} before staging`)
    }
    const dst = join(binDir, `${name}-${triple}${ext}`)
    copyFileSync(src, dst)
    if (process.platform !== 'win32') {
      chmodSync(dst, 0o755)
    }
    console.log(`staged sidecar: ${dst}`)
  }
}

function copySiblingSidecars({ debug, triple, useExplicitTarget }) {
  const ext = extForTriple(triple)
  const srcDir = sidecarSourceDir({ debug, triple, useExplicitTarget })
  const dstDir = tauriTargetDir({ debug, triple, useExplicitTarget })
  mkdirSync(dstDir, { recursive: true })

  for (const name of SIDECAR_BINS) {
    const src = join(srcDir, `${name}${ext}`)
    const dst = join(dstDir, `${name}${ext}`)
    copyFileSync(src, dst)
    if (process.platform !== 'win32') {
      chmodSync(dst, 0o755)
    }
    console.log(`copied sibling sidecar: ${dst}`)
  }
}

function stageInstallers({ debug, triple, useExplicitTarget, rawVersion }) {
  const bundleDir = join(tauriTargetDir({ debug, triple, useExplicitTarget }), 'bundle')
  if (!existsSync(bundleDir)) return

  const platformToken = platformTokenFromTriple(triple)
  const arch = targetArchFromTriple(triple)
  if (!platformToken) return

  const rules = [
    { subdir: 'nsis', match: (f) => /-setup\.exe$/i.test(f), ext: 'exe' },
    { subdir: 'msi', match: (f) => /\.msi$/i.test(f), ext: 'msi' },
    { subdir: 'dmg', match: (f) => /\.dmg$/i.test(f), ext: 'dmg' },
    { subdir: 'appimage', match: (f) => /\.AppImage$/i.test(f), ext: 'AppImage' },
    { subdir: 'deb', match: (f) => /\.deb$/i.test(f), ext: 'deb' }
  ]

  mkdirSync(RELEASE_DIR, { recursive: true })
  const staged = []
  for (const rule of rules) {
    const dir = join(bundleDir, rule.subdir)
    if (!existsSync(dir)) continue
    const files = readdirSync(dir)
      .filter((f) => rule.match(f))
      .map((f) => ({ name: f, full: join(dir, f), mtime: statSync(join(dir, f)).mtimeMs }))
      .sort((a, b) => b.mtime - a.mtime)
    if (files.length === 0) continue
    const src = files[0].full
    const destName = canonicalInstallerName({ rawVersion, platformToken, arch, ext: rule.ext })
    const dest = join(RELEASE_DIR, destName)
    copyFileSync(src, dest)
    const mb = (statSync(dest).size / (1024 * 1024)).toFixed(2)
    staged.push({ dest, mb })
  }

  for (const item of staged) {
    console.log(`staged installer: ${item.dest} (${item.mb} MiB)`)
  }
}

function buildChildEnv({ notarize }) {
  const env = { ...process.env }
  if (process.platform === 'darwin' && !notarize) {
    for (const key of MAC_NOTARIZE_ENV_VARS) {
      delete env[key]
    }
  }
  return env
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

  assertFrontendBuilt({ requireMobile: opts.bundle })

  const hostTriple = detectHostTriple()
  const triple = opts.target ?? hostTriple
  const useExplicitTarget = Boolean(opts.target && opts.target !== hostTriple)
  console.log(`packaging warmstart ${version} (raw: ${rawVersion}, triple: ${triple})`)

  buildSidecars({ debug: opts.debug, triple, useExplicitTarget })
  stageSidecars({ debug: opts.debug, triple, useExplicitTarget })

  if (opts.noBundle) {
    const args = [
      'build',
      '--manifest-path',
      'src-tauri/Cargo.toml',
      ...(useExplicitTarget ? ['--target', triple] : []),
      ...(opts.debug ? [] : ['--release'])
    ]
    runCmd('cargo', args, `src-tauri build (${opts.debug ? 'debug' : 'release'})`)
    copySiblingSidecars({ debug: opts.debug, triple, useExplicitTarget })

    if (opts.run) {
      const ext = extForTriple(triple)
      const bin = join(tauriTargetDir({ debug: opts.debug, triple, useExplicitTarget }), `warmstart-tauri${ext}`)
      runCmd(bin, [], 'run warmstart-tauri')
    }
    return
  }

  const overlayPath = join(tmpdir(), `warmstart-tauri-overlay-${process.pid}-${Date.now()}.json`)
  try {
    writeFileSync(overlayPath, `${JSON.stringify(overlay, null, 2)}\n`, 'utf8')
    const bundleArgs = opts.bundles
      ? ['--bundles', opts.bundles]
      : process.platform === 'win32' && hasNonNumericPrerelease(version)
        ? ['--bundles', 'nsis']
        : []
    const targetArgs = useExplicitTarget ? ['--target', triple] : []
    const args = [
      'tauri',
      'build',
      '--config',
      overlayPath,
      ...targetArgs,
      ...bundleArgs,
      ...(opts.debug ? ['--debug'] : [])
    ]
    const childEnv = buildChildEnv({ notarize: opts.notarize })
    runCmd('cargo', args, `cargo tauri build (${opts.debug ? 'debug' : 'release'})`, REPO, childEnv)
    stageInstallers({ debug: opts.debug, triple, useExplicitTarget, rawVersion })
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
