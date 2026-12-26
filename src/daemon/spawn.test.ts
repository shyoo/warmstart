import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { describe, expect, it, vi } from 'vitest'
import type * as childProcess from 'node:child_process'
import { createRun, run, runShellCommand, type ShellCommandError } from './spawn.js'

describe('createRun', () => {
  it('defaults windowsHide to true when options are omitted', async () => {
    const mockExec = vi.fn(
      (_file: string, _args: readonly string[], _options: childProcess.ExecFileOptions, cb: (err: null, res: { stdout: string; stderr: string }) => void) => {
        cb(null, { stdout: 'ok', stderr: '' })
      }
    ) as unknown as typeof childProcess.execFile

    const customRun = createRun(mockExec)
    await customRun('node', ['--version'])

    expect(mockExec).toHaveBeenCalled()
    const lastCall = (mockExec as unknown as { mock: { calls: unknown[][] } }).mock.calls[0]
    expect(lastCall?.[0]).toBe('node')
    expect(lastCall?.[1]).toEqual(['--version'])
    expect(lastCall?.[2]).toMatchObject({ windowsHide: true })
  })

  it('defaults windowsHide to true when options are provided without windowsHide', async () => {
    const mockExec = vi.fn(
      (_file: string, _args: readonly string[], _options: childProcess.ExecFileOptions, cb: (err: null, res: { stdout: string; stderr: string }) => void) => {
        cb(null, { stdout: 'ok', stderr: '' })
      }
    ) as unknown as typeof childProcess.execFile

    const customRun = createRun(mockExec)
    await customRun('node', ['--version'], { timeout: 10_000, maxBuffer: 1024 * 1024 })

    expect(mockExec).toHaveBeenCalled()
    const lastCall = (mockExec as unknown as { mock: { calls: unknown[][] } }).mock.calls[0]
    expect(lastCall?.[2]).toMatchObject({
      windowsHide: true,
      timeout: 10_000,
      maxBuffer: 1024 * 1024
    })
  })

  it('allows overriding windowsHide if explicitly passed', async () => {
    const mockExec = vi.fn(
      (_file: string, _args: readonly string[], _options: childProcess.ExecFileOptions, cb: (err: null, res: { stdout: string; stderr: string }) => void) => {
        cb(null, { stdout: 'ok', stderr: '' })
      }
    ) as unknown as typeof childProcess.execFile

    const customRun = createRun(mockExec)
    await customRun('node', ['--version'], { windowsHide: false })

    expect(mockExec).toHaveBeenCalled()
    const lastCall = (mockExec as unknown as { mock: { calls: unknown[][] } }).mock.calls[0]
    expect((lastCall?.[2] as childProcess.ExecFileOptions).windowsHide).toBe(false)
  })

  it('handles invocation without args: run(file, options)', async () => {
    const mockExec = vi.fn(
      (_file: string, _options: childProcess.ExecFileOptions, cb: (err: null, res: { stdout: string; stderr: string }) => void) => {
        cb(null, { stdout: 'ok', stderr: '' })
      }
    ) as unknown as typeof childProcess.execFile

    const customRun = createRun(mockExec)
    await customRun('node', { timeout: 5000 })

    expect(mockExec).toHaveBeenCalled()
    const lastCall = (mockExec as unknown as { mock: { calls: unknown[][] } }).mock.calls[0]
    expect(lastCall?.[0]).toBe('node')
    expect(lastCall?.[1]).toMatchObject({ windowsHide: true, timeout: 5000 })
  })

  it('handles invocation with only file: run(file)', async () => {
    const mockExec = vi.fn(
      (_file: string, _options: childProcess.ExecFileOptions, cb: (err: null, res: { stdout: string; stderr: string }) => void) => {
        cb(null, { stdout: 'ok', stderr: '' })
      }
    ) as unknown as typeof childProcess.execFile

    const customRun = createRun(mockExec)
    await customRun('node')

    expect(mockExec).toHaveBeenCalled()
    const lastCall = (mockExec as unknown as { mock: { calls: unknown[][] } }).mock.calls[0]
    expect(lastCall?.[0]).toBe('node')
    expect(lastCall?.[1]).toMatchObject({ windowsHide: true })
  })

  it('executes real commands successfully and returns stdout', async () => {
    const { stdout } = await run(process.execPath, ['-e', 'console.log("spawn-ok")'])
    expect(stdout.trim()).toBe('spawn-ok')
  })
})

function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === 'EPERM'
  }
}

describe('runShellCommand', () => {
  it('resolves stdout and stderr on exit 0', async () => {
    const res = await runShellCommand(
      `"${process.execPath}" -e "console.log('hello');console.error('warn')"`,
      { cwd: process.cwd(), timeout: 10_000 }
    )
    expect(res.stdout.trim()).toBe('hello')
    expect(res.stderr.trim()).toBe('warn')
  })

  it('rejects with exit code and captured output on non-zero exit', async () => {
    let caught: ShellCommandError | null = null
    try {
      await runShellCommand(
        `"${process.execPath}" -e "console.log('out');console.error('boom');process.exit(3)"`,
        { cwd: process.cwd(), timeout: 10_000 }
      )
    } catch (err) {
      caught = err as ShellCommandError
    }
    expect(caught).not.toBeNull()
    expect(caught?.code).toBe(3)
    expect(caught?.stdout.trim()).toBe('out')
    expect(caught?.stderr.trim()).toBe('boom')
    expect(caught?.timedOut).toBeUndefined()
  })

  it('kills the entire descendant process tree on timeout and settles promptly', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'warmstart-spawn-tree-'))
    const pidFile = join(dir, 'grandchild.pid')
    const scriptFile = join(dir, 'hang.cjs')
    try {
      writeFileSync(
        scriptFile,
        `const { spawn } = require('node:child_process');\n` +
          `const fs = require('node:fs');\n` +
          `const child = spawn(process.execPath, ['-e', 'setTimeout(()=>{}, 30000)'], { stdio: 'inherit' });\n` +
          `fs.writeFileSync(process.argv[2], String(child.pid));\n` +
          `setTimeout(()=>{}, 30000);\n`
      )
      let caught: ShellCommandError | null = null
      try {
        await runShellCommand(`"${process.execPath}" "${scriptFile}" "${pidFile}"`, {
          cwd: dir,
          timeout: 800
        })
      } catch (err) {
        caught = err as ShellCommandError
      }
      expect(caught).not.toBeNull()
      expect(caught?.timedOut).toBe(true)
      expect(caught?.message).toMatch(/timed out/i)

      const grandchildPid = Number(readFileSync(pidFile, 'utf8').trim())
      expect(Number.isInteger(grandchildPid) && grandchildPid > 0).toBe(true)

      const deadline = Date.now() + 2000
      while (Date.now() < deadline && isProcessAlive(grandchildPid)) {
        await new Promise((r) => setTimeout(r, 50))
      }
      expect(isProcessAlive(grandchildPid)).toBe(false)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
