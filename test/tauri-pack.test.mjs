import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  canonicalInstallerName,
  platformTokenFromTriple,
  targetArchFromTriple,
  toTauriSemver
} from '../scripts/pack-tauri.mjs'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const PACK_SCRIPT = join(REPO, 'scripts', 'pack-tauri.mjs')
const DEV_SCRIPT = join(REPO, 'scripts', 'dev-tauri.mjs')
const TAURI_CONF = join(REPO, 'src-tauri', 'tauri.conf.json')
const TAURI_GITIGNORE = join(REPO, 'src-tauri', '.gitignore')
const TAURI_BINARIES_DIR = join(REPO, 'src-tauri', 'binaries')
const PACKAGE_JSON = join(REPO, 'package.json')

const SEMVER_RE = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/

let passed = 0
function check(label, cond, detail = '') {
  if (!cond) {
    throw new Error(`FAIL: ${label}${detail ? ` (${detail})` : ''}`)
  }
  passed += 1
  console.log(`PASS  ${label}${detail ? ` — ${detail}` : ''}`)
}

// 1. --dry-run produces valid overlay config without mutating the tree.
const binariesExistedBefore = existsSync(TAURI_BINARIES_DIR)
const dryRunOut = execFileSync(process.execPath, [PACK_SCRIPT, '--dry-run'], {
  cwd: REPO,
  encoding: 'utf8',
  stdio: ['ignore', 'pipe', 'pipe']
})
const overlay = JSON.parse(dryRunOut)

const buildMeta = overlay?.version?.split('+')[1]
check(
  '--dry-run emits MSI-safe SemVer version',
  typeof overlay?.version === 'string' &&
    SEMVER_RE.test(overlay.version) &&
    (buildMeta === undefined || (/^\d+$/.test(buildMeta) && Number(buildMeta) <= 65535)),
  overlay?.version
)
check(
  '--dry-run includes all three externalBin sidecars',
  Array.isArray(overlay?.bundle?.externalBin) &&
    overlay.bundle.externalBin.length === 3 &&
    overlay.bundle.externalBin[0] === 'binaries/warmstart-daemon' &&
    overlay.bundle.externalBin[1] === 'binaries/warmstart-agent' &&
    overlay.bundle.externalBin[2] === 'binaries/warmstart-mcp',
  JSON.stringify(overlay?.bundle?.externalBin)
)
check(
  '--dry-run maps costmodels, benchmarks, and mobile resources cleanly',
  overlay?.bundle?.resources &&
    !Array.isArray(overlay.bundle.resources) &&
    overlay.bundle.resources['../costmodels'] === 'costmodels' &&
    overlay.bundle.resources['../benchmarks'] === 'benchmarks' &&
    overlay.bundle.resources['../out/mobile'] === 'mobile',
  JSON.stringify(overlay?.bundle?.resources)
)
check(
  '--dry-run sets windows.webviewInstallMode.type to embedBootstrapper',
  overlay?.bundle?.windows?.webviewInstallMode?.type === 'embedBootstrapper',
  JSON.stringify(overlay?.bundle?.windows?.webviewInstallMode)
)
check(
  '--dry-run does not create src-tauri/binaries/',
  binariesExistedBefore || !existsSync(TAURI_BINARIES_DIR)
)

// 2. Version normalization helper and WARMSTART_VERSION override.
const overrideOut = execFileSync(process.execPath, [PACK_SCRIPT, '--dry-run'], {
  cwd: REPO,
  encoding: 'utf8',
  env: { ...process.env, WARMSTART_VERSION: 'v1.2.3' },
  stdio: ['ignore', 'pipe', 'pipe']
})
const overrideOverlay = JSON.parse(overrideOut)
check('WARMSTART_VERSION override reaches overlay config', overrideOverlay.version === '1.2.3')
assert.equal(toTauriSemver('0.3.18'), '0.3.18')
assert.equal(toTauriSemver('0.3.18+53.gbd32a5a30'), '0.3.18+53')
assert.equal(toTauriSemver('0.3.18-rc.1+4.gabc1234'), '0.3.18-rc.1')
assert.equal(toTauriSemver('0.3.18+dirty'), '0.3.18')
assert.equal(toTauriSemver('0.3.18+42'), '0.3.18+42')
check('toTauriSemver normalizes git describe metadata to MSI-safe SemVer', true)
assert.equal(targetArchFromTriple('aarch64-apple-darwin'), 'arm64')
assert.equal(targetArchFromTriple('x86_64-pc-windows-msvc'), 'x64')
assert.equal(platformTokenFromTriple('x86_64-pc-windows-msvc'), 'win')
assert.equal(platformTokenFromTriple('aarch64-apple-darwin'), 'mac')
assert.equal(platformTokenFromTriple('x86_64-unknown-linux-gnu'), 'linux')
assert.equal(
  canonicalInstallerName({ rawVersion: 'v0.4.0', platformToken: 'win', arch: 'x64', ext: 'exe' }),
  'warmstart-0.4.0-win-x64.exe'
)
check('target triple and canonical installer name helpers match update naming', true)

// 2b. dev-tauri.mjs --dry-run emits valid devUrl overlay.
const devDryRunOut = execFileSync(process.execPath, [DEV_SCRIPT, '--dry-run'], {
  cwd: REPO,
  encoding: 'utf8',
  stdio: ['ignore', 'pipe', 'pipe']
})
const devOverlay = JSON.parse(devDryRunOut)
check(
  'dev-tauri.mjs --dry-run emits build.devUrl overlay',
  typeof devOverlay?.build?.devUrl === 'string' && devOverlay.build.devUrl.startsWith('http://127.0.0.1:'),
  JSON.stringify(devOverlay?.build)
)

// 3. Tracked src-tauri/tauri.conf.json remains free of externalBin and carries production bundle metadata.
const tauriConf = JSON.parse(readFileSync(TAURI_CONF, 'utf8'))
const macIconPath = 'icons/icon.icns'
check('Tauri config includes the macOS app icon', tauriConf.bundle.icon.includes(macIconPath))
const macIcon = readFileSync(join(dirname(TAURI_CONF), macIconPath))
check(
  'macOS app icon has a valid ICNS header and payload',
  macIcon.length > 8 && macIcon.toString('ascii', 0, 4) === 'icns' &&
    macIcon.readUInt32BE(4) === macIcon.length
)
check(
  'tracked src-tauri/tauri.conf.json has no externalBin entry',
  tauriConf?.externalBin === undefined && tauriConf?.bundle?.externalBin === undefined
)
check(
  'tracked src-tauri/tauri.conf.json sets macOS hardenedRuntime and Windows currentUser NSIS mode',
  tauriConf?.bundle?.macOS?.hardenedRuntime === true &&
    tauriConf?.bundle?.windows?.nsis?.installMode === 'currentUser'
)

// 4. src-tauri/.gitignore ignores binaries/.
const gitignoreLines = readFileSync(TAURI_GITIGNORE, 'utf8')
  .split(/\r?\n/)
  .map((line) => line.trim())
check('src-tauri/.gitignore ignores binaries/', gitignoreLines.includes('binaries/'))

// 5. package.json wires the Tauri build and smoke test entry points.
const pkg = JSON.parse(readFileSync(PACKAGE_JSON, 'utf8'))
check(
  'package.json routes dev, pack, dist, and test:pack through Tauri',
  pkg?.scripts?.dev === 'node scripts/dev-tauri.mjs' &&
    pkg?.scripts?.pack === 'npm run build && node scripts/pack-tauri.mjs --no-bundle' &&
    pkg?.scripts?.dist === 'npm run build && node scripts/pack-tauri.mjs' &&
    pkg?.scripts?.['dist:win'] === 'npm run build && node scripts/pack-tauri.mjs --win' &&
    pkg?.scripts?.['dist:mac'] === 'npm run build && node scripts/pack-tauri.mjs --mac' &&
    pkg?.scripts?.['dist:mac:release'] === 'npm run build && node scripts/pack-tauri.mjs --mac --notarize' &&
    pkg?.scripts?.['dist:linux'] === 'npm run build && node scripts/pack-tauri.mjs --linux' &&
    pkg?.scripts?.['test:pack'] === 'node test/tauri-smoke.test.mjs --require-bin',
  JSON.stringify({
    dev: pkg?.scripts?.dev,
    pack: pkg?.scripts?.pack,
    dist: pkg?.scripts?.dist,
    testPack: pkg?.scripts?.['test:pack']
  })
)
check(
  'package.json defines pack:tauri script',
  pkg?.scripts?.['pack:tauri'] === 'node scripts/pack-tauri.mjs --no-bundle --debug',
  pkg?.scripts?.['pack:tauri']
)
check(
  'package.json defines dist:tauri script',
  pkg?.scripts?.['dist:tauri'] === 'node scripts/pack-tauri.mjs',
  pkg?.scripts?.['dist:tauri']
)

console.log(`\nAll ${passed} tauri-pack checks passed.`)
