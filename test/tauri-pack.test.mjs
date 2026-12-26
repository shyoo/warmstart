import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { toTauriSemver } from '../scripts/pack-tauri.mjs'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const PACK_SCRIPT = join(REPO, 'scripts', 'pack-tauri.mjs')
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
  '--dry-run includes costmodels and benchmarks resources',
  Array.isArray(overlay?.bundle?.resources) &&
    overlay.bundle.resources.length === 2 &&
    overlay.bundle.resources[0] === '../costmodels' &&
    overlay.bundle.resources[1] === '../benchmarks',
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

// 3. Tracked src-tauri/tauri.conf.json remains free of externalBin.
const tauriConf = JSON.parse(readFileSync(TAURI_CONF, 'utf8'))
check(
  'tracked src-tauri/tauri.conf.json has no externalBin entry',
  tauriConf?.externalBin === undefined && tauriConf?.bundle?.externalBin === undefined
)

// 4. src-tauri/.gitignore ignores binaries/.
const gitignoreLines = readFileSync(TAURI_GITIGNORE, 'utf8')
  .split(/\r?\n/)
  .map((line) => line.trim())
check('src-tauri/.gitignore ignores binaries/', gitignoreLines.includes('binaries/'))

// 5. package.json exposes pack:tauri and dist:tauri scripts.
const pkg = JSON.parse(readFileSync(PACKAGE_JSON, 'utf8'))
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
