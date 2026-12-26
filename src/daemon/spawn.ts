import { execFile, execFileSync, spawn as spawnChild, type ExecFileOptions } from 'node:child_process'
import { promisify } from 'node:util'

export interface ShellCommandOptions {
  cwd: string
  env?: NodeJS.ProcessEnv
  timeout?: number
  maxBuffer?: number
}

export interface ShellCommandError extends Error {
  stdout: string
  stderr: string
  code: number | null
  signal: NodeJS.Signals | null
  timedOut?: boolean
}

/**
 * Terminate a process and all of its descendants.
 *
 * On Windows, child processes spawned by CLI wrappers (e.g. node-pty conpty or cmd.exe wrappers around
 * claude.exe) do not receive SIGTERM/SIGKILL when the parent is killed with plain process.kill().
 * `taskkill /PID <pid> /T /F` forces termination of the entire process tree.
 */
export function killProcessTree(pid: number): void {
  if (!pid) return
  try {
    if (process.platform === 'win32') {
      execFileSync('taskkill', ['/PID', String(pid), '/T', '/F'], {
        stdio: 'ignore',
        windowsHide: true
      })
    } else {
      try {
        process.kill(-pid, 'SIGKILL')
      } catch {
        process.kill(pid, 'SIGKILL')
      }
    }
  } catch {
    // Process or process tree already exited.
  }
}

/**
 * Run a shell command with process-tree termination on timeout or output overflow.
 *
 * Plain `execFile(..., { shell: true, timeout })` on Windows only kills `cmd.exe`, leaving
 * descendant test binaries alive (and holding inherited stdout/stderr pipes open). Spawning with
 * `killProcessTree` and a short post-kill close guard ensures timeouts always settle and free the
 * queue.
 */
export function runShellCommand(
  command: string,
  options: ShellCommandOptions
): Promise<{ stdout: string; stderr: string }> {
  const timeoutMs = options.timeout ?? 30 * 60 * 1000
  const maxBuffer = options.maxBuffer ?? 8 * 1024 * 1024

  return new Promise((resolve, reject) => {
    const child = spawnChild(command, {
      cwd: options.cwd,
      env: options.env,
      shell: true,
      windowsHide: true,
      detached: process.platform !== 'win32',
      stdio: ['ignore', 'pipe', 'pipe']
    })

    let stdout = ''
    let stderr = ''
    let totalBytes = 0
    let settled = false
    let timedOut = false
    let overflowed = false
    let timeoutTimer: NodeJS.Timeout | undefined
    let safetyTimer: NodeJS.Timeout | undefined

    const clearTimers = (): void => {
      if (timeoutTimer) {
        clearTimeout(timeoutTimer)
        timeoutTimer = undefined
      }
      if (safetyTimer) {
        clearTimeout(safetyTimer)
        safetyTimer = undefined
      }
    }

    const makeError = (
      message: string,
      code: number | null,
      signal: NodeJS.Signals | null
    ): ShellCommandError => {
      const err = new Error(message) as ShellCommandError
      err.stdout = stdout
      err.stderr = stderr
      err.code = code
      err.signal = signal
      if (timedOut) err.timedOut = true
      return err
    }

    const finishReject = (err: ShellCommandError): void => {
      if (settled) return
      settled = true
      clearTimers()
      reject(err)
    }

    const finishResolve = (): void => {
      if (settled) return
      settled = true
      clearTimers()
      resolve({ stdout, stderr })
    }

    const killWithGuard = (reasonMessage: string): void => {
      if (child.pid) killProcessTree(child.pid)
      if (!safetyTimer) {
        safetyTimer = setTimeout(() => {
          child.stdout?.destroy()
          child.stderr?.destroy()
          finishReject(makeError(reasonMessage, null, 'SIGKILL'))
        }, 2000)
        safetyTimer.unref?.()
      }
    }

    const onChunk = (target: 'stdout' | 'stderr', chunk: Buffer | string): void => {
      const buf = typeof chunk === 'string' ? Buffer.from(chunk) : chunk
      if (totalBytes + buf.length > maxBuffer) {
        if (!overflowed) {
          overflowed = true
          const remaining = Math.max(0, maxBuffer - totalBytes)
          if (remaining > 0) {
            const slice = buf.subarray(0, remaining).toString('utf8')
            if (target === 'stdout') stdout += slice
            else stderr += slice
            totalBytes += remaining
          }
          killWithGuard(`Command exceeded maxBuffer (${maxBuffer} bytes): ${command}`)
        }
        return
      }
      totalBytes += buf.length
      const text = buf.toString('utf8')
      if (target === 'stdout') stdout += text
      else stderr += text
    }

    child.stdout?.on('data', (chunk: Buffer) => onChunk('stdout', chunk))
    child.stderr?.on('data', (chunk: Buffer) => onChunk('stderr', chunk))

    if (timeoutMs > 0) {
      timeoutTimer = setTimeout(() => {
        timedOut = true
        killWithGuard(`Command timed out after ${Math.round(timeoutMs / 1000)}s: ${command}`)
      }, timeoutMs)
      timeoutTimer.unref?.()
    }

    child.once('error', (err) => {
      const shellErr = err as ShellCommandError
      shellErr.stdout = stdout
      shellErr.stderr = stderr
      shellErr.code = null
      shellErr.signal = null
      finishReject(shellErr)
    })

    child.once('close', (code, signal) => {
      if (timedOut) {
        finishReject(
          makeError(`Command timed out after ${Math.round(timeoutMs / 1000)}s: ${command}`, code, signal)
        )
        return
      }
      if (overflowed) {
        finishReject(
          makeError(`Command exceeded maxBuffer (${maxBuffer} bytes): ${command}`, code, signal)
        )
        return
      }
      if (code === 0) {
        finishResolve()
        return
      }
      finishReject(
        makeError(
          `Command failed${code !== null ? ` (exit ${code})` : signal ? ` (${signal})` : ''}: ${command}`,
          code,
          signal
        )
      )
    })
  })
}

export function createRun(exec: typeof execFile = execFile) {
  const baseRun = promisify(exec)

  return ((file: string, ...rest: unknown[]) => {
    if (Array.isArray(rest[0])) {
      const [args, options] = rest as [readonly string[], ExecFileOptions | undefined]
      return baseRun(file, args, { windowsHide: true, ...options })
    }
    if (rest[0] && typeof rest[0] === 'object') {
      const [options] = rest as [ExecFileOptions]
      return baseRun(file, { windowsHide: true, ...options })
    }
    return baseRun(file, { windowsHide: true })
  }) as typeof baseRun
}

/**
 * The daemon's one promise-based `execFile` runner.
 *
 * ⛔ Defaults `windowsHide: true` on every call. A daemon running in the background must never
 * flash a console window on the operator's desktop (e.g. during periodic quota probes, git sweeps,
 * or version detection), which steals focus from foreground and full-screen applications.
 *
 * Call sites keep their own timeout, environment and `maxBuffer`: those are properties of the
 * command being run, while the conversion from Node's callback API is not.
 */
export const run = createRun()


