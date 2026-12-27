import { spawn } from 'node:child_process'
import { availableParallelism } from 'node:os'
import { resolve } from 'node:path'

const eslintBin = resolve(import.meta.dirname, '..', 'node_modules', 'eslint', 'bin', 'eslint.js')
const forwarded = process.argv.slice(2)
const hasConcurrency = forwarded.some((arg) => arg === '--concurrency' || arg.startsWith('--concurrency='))
const concurrency = Math.min(4, Math.max(1, availableParallelism()))
const args = [
  eslintBin,
  ...(hasConcurrency ? [] : [`--concurrency=${concurrency}`]),
  ...(forwarded.length > 0 ? forwarded : ['.'])
]

const child = spawn(process.execPath, args, {
  stdio: 'inherit',
  windowsHide: true
})

child.on('error', (err) => {
  console.error(`[lint] failed to start eslint: ${err.message}`)
  process.exit(1)
})

child.on('exit', (code, signal) => {
  if (signal) process.kill(process.pid, signal)
  process.exit(code ?? 1)
})
