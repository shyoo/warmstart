import { spawn } from 'node:child_process'
import { realpathSync } from 'node:fs'
import { resolve } from 'node:path'

function canonicalDir(dir) {
  try {
    return realpathSync.native(dir)
  } catch {
    return dir
  }
}

const root = canonicalDir(resolve(import.meta.dirname, '..'))
const BINS = {
  tsc: resolve(root, 'node_modules', 'typescript', 'bin', 'tsc'),
  'electron-vite': resolve(root, 'node_modules', 'electron-vite', 'bin', 'electron-vite.js'),
  vite: resolve(root, 'node_modules', 'vite', 'bin', 'vite.js'),
  eslint: resolve(root, 'node_modules', 'eslint', 'bin', 'eslint.js')
}

function splitArgs(command) {
  const tokens = []
  const re = /"([^"]*)"|'([^']*)'|(\S+)/g
  let match
  while ((match = re.exec(command)) !== null) {
    tokens.push(match[1] ?? match[2] ?? match[3])
  }
  return tokens
}

function resolveInvocation(command) {
  const tokens = splitArgs(command)
  if (tokens.length === 0) {
    throw new Error(`Empty command passed to run-parallel: ${JSON.stringify(command)}`)
  }
  const [name, ...rest] = tokens
  if (name === 'node') {
    return { bin: process.execPath, args: rest }
  }
  const binScript = BINS[name]
  if (binScript) {
    return { bin: process.execPath, args: [binScript, ...rest] }
  }
  throw new Error(`Unsupported command "${name}" in run-parallel.mjs`)
}

const commands = process.argv.slice(2)
if (commands.length === 0) {
  console.error('Usage: node scripts/run-parallel.mjs "<cmd1>" "<cmd2>" ...')
  process.exit(1)
}

const children = []
let failed = false

const results = await Promise.all(
  commands.map(
    (command) =>
      new Promise((res) => {
        let invocation
        try {
          invocation = resolveInvocation(command)
        } catch (err) {
          console.error(`[run-parallel] ${err.message}`)
          res(1)
          return
        }
        const child = spawn(invocation.bin, invocation.args, {
          cwd: root,
          stdio: 'inherit',
          windowsHide: true
        })
        children.push(child)
        child.on('error', (err) => {
          console.error(`[run-parallel] failed to start "${command}": ${err.message}`)
          failed = true
          res(1)
        })
        child.on('exit', (code, signal) => {
          const status = code ?? (signal ? 1 : 0)
          if (status !== 0 && !failed) {
            failed = true
            for (const other of children) {
              if (other !== child && other.exitCode === null && !other.killed) {
                other.kill()
              }
            }
          }
          res(status)
        })
      })
  )
)

const firstFailure = results.find((code) => code !== 0) ?? 0
process.exit(firstFailure)
