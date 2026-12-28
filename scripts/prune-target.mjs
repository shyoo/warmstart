// Automatic Rust `target/` size-cap pruner for pooled Warmstart worktrees.
//
// Cargo retains old hash-suffixed `.rlib`, `.exe`, `.pdb`, and `incremental/` outputs
// across branch switches, which otherwise grows Windows MSVC worktrees rapidly.
// Invoked from `.warmstart/project.json` `prepare` (or manually via `node scripts/prune-target.mjs`):
//   1. Fast-exits if a target directory is below `maxGiB` (12 GiB for root `target`,
//      8 GiB for `src-tauri/target`).
//   2. First removes stale artifacts older than `staleHours` (default 12h) in
//      `debug/deps`, `debug/examples`, and whole crate subdirs in `debug/incremental`.
//   3. If total size still exceeds `maxGiB` (e.g. heavy same-day task churn), evicts
//      oldest artifacts by mtime (LRU) down to `lowWaterGiB` so recent incremental
//      outputs stay warm while disk usage stays strictly bounded.
//
// Never exits non-zero: a locked file or transient I/O error must not block task setup.

import fs from 'node:fs'
import path from 'node:path'

const GIB = 1024 ** 3
const STALE_MS = Number(process.env.WARMSTART_TARGET_STALE_HOURS ?? 12) * 3600 * 1000

const TARGETS = [
  {
    rel: 'target',
    maxBytes: Number(process.env.WARMSTART_TARGET_MAX_GIB ?? 12) * GIB,
    lowWaterBytes: Number(process.env.WARMSTART_TARGET_LOW_GIB ?? 8) * GIB
  },
  {
    rel: path.join('src-tauri', 'target'),
    maxBytes: Number(process.env.WARMSTART_TAURI_TARGET_MAX_GIB ?? 8) * GIB,
    lowWaterBytes: Number(process.env.WARMSTART_TAURI_TARGET_LOW_GIB ?? 5) * GIB
  }
]

function sumDirBytes(dir) {
  let total = 0
  const stack = [dir]
  while (stack.length > 0) {
    const cur = stack.pop()
    let entries
    try {
      entries = fs.readdirSync(cur, { withFileTypes: true })
    } catch {
      continue
    }
    for (const ent of entries) {
      if (ent.isSymbolicLink()) continue
      const full = path.join(cur, ent.name)
      if (ent.isDirectory()) {
        stack.push(full)
      } else if (ent.isFile()) {
        try {
          total += fs.statSync(full).size
        } catch {
          // Ignore concurrently removed or inaccessible files.
        }
      }
    }
  }
  return total
}

function collectPrunableUnits(targetDir) {
  const units = []
  const debugDir = path.join(targetDir, 'debug')
  if (!fs.existsSync(debugDir)) return units

  for (const sub of ['deps', 'examples']) {
    const dir = path.join(debugDir, sub)
    let entries
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true })
    } catch {
      continue
    }
    for (const ent of entries) {
      if (!ent.isFile()) continue
      const full = path.join(dir, ent.name)
      try {
        const st = fs.statSync(full)
        units.push({ path: full, isDir: false, size: st.size, mtimeMs: st.mtimeMs })
      } catch {
        // Ignore concurrently removed files.
      }
    }
  }

  const incDir = path.join(debugDir, 'incremental')
  try {
    for (const ent of fs.readdirSync(incDir, { withFileTypes: true })) {
      if (!ent.isDirectory()) continue
      const full = path.join(incDir, ent.name)
      try {
        const st = fs.statSync(full)
        const size = sumDirBytes(full)
        units.push({ path: full, isDir: true, size, mtimeMs: st.mtimeMs })
      } catch {
        // Ignore concurrently removed directories.
      }
    }
  } catch {
    // Ignore if debug/incremental does not exist.
  }

  return units
}

function removeUnit(unit) {
  try {
    if (unit.isDir) {
      fs.rmSync(unit.path, { recursive: true, force: true })
    } else {
      fs.unlinkSync(unit.path)
    }
    return !fs.existsSync(unit.path)
  } catch {
    return false
  }
}

function pruneTarget({ rel, maxBytes, lowWaterBytes }) {
  const targetDir = path.resolve(process.cwd(), rel)
  if (!fs.existsSync(targetDir)) return

  let currentBytes = sumDirBytes(targetDir)
  if (currentBytes <= maxBytes) return

  const beforeGiB = (currentBytes / GIB).toFixed(2)
  const cutoffMs = Date.now() - STALE_MS
  const units = collectPrunableUnits(targetDir)
  units.sort((a, b) => a.mtimeMs - b.mtimeMs)

  let freedBytes = 0
  const remaining = []

  for (const u of units) {
    if (u.mtimeMs < cutoffMs) {
      if (removeUnit(u)) {
        freedBytes += u.size
        currentBytes -= u.size
      }
    } else {
      remaining.push(u)
    }
  }

  if (currentBytes > maxBytes) {
    for (const u of remaining) {
      if (currentBytes <= lowWaterBytes) break
      if (removeUnit(u)) {
        freedBytes += u.size
        currentBytes -= u.size
      }
    }
  }

  const afterGiB = Math.max(0, currentBytes / GIB).toFixed(2)
  const freedGiB = (freedBytes / GIB).toFixed(2)
  console.log(`[prune-target] ${rel}: ${beforeGiB} GiB -> ${afterGiB} GiB (freed ${freedGiB} GiB)`)
}

try {
  for (const cfg of TARGETS) {
    pruneTarget(cfg)
  }
} catch (err) {
  console.warn(`[prune-target] non-fatal warning: ${err?.message ?? err}`)
}
