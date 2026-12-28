import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { homedir, tmpdir } from 'node:os'
import { delimiter, join } from 'node:path'
import { samePath } from './fspath.js'
import { describe, expect, it } from 'vitest'
import {
  augmentPath,
  clearWhichCache,
  formatCmdInvocation,
  pathKey,
  quoteCmdArg,
  spawnEnv,
  unwrapForPty,
  which,
  withAugmentedPath
} from './which.js'

describe('quoteCmdArg', () => {
  it('quotes empty string as double quotes', () => {
    expect(quoteCmdArg('')).toBe('""')
  })

  it('leaves clean arguments untouched', () => {
    expect(quoteCmdArg('--version')).toBe('--version')
    expect(quoteCmdArg('exec')).toBe('exec')
    expect(quoteCmdArg('abc123_-')).toBe('abc123_-')
  })

  it('quotes arguments containing spaces', () => {
    expect(quoteCmdArg('C:\\Users\\Sunghwan Yoo')).toBe('"C:\\Users\\Sunghwan Yoo"')
    expect(quoteCmdArg('foo bar')).toBe('"foo bar"')
  })

  it('doubles trailing backslashes before the closing quote', () => {
    expect(quoteCmdArg('C:\\Users\\Sunghwan Yoo\\')).toBe('"C:\\Users\\Sunghwan Yoo\\\\"')
  })

  it('escapes internal quotes and backslashes preceding them', () => {
    expect(quoteCmdArg('foo"bar')).toBe('"foo\\"bar"')
    expect(quoteCmdArg('foo\\"bar')).toBe('"foo\\\\\\"bar"')
  })
})

describe('formatCmdInvocation', () => {
  it('does nothing on non-cmd.exe commands', () => {
    const res = formatCmdInvocation('git.exe', ['merge-base', 'main'])
    expect(res).toEqual({ command: 'git.exe', args: ['merge-base', 'main'] })
    expect(res.windowsVerbatimArguments).toBeUndefined()
  })

  it('formats cmd.exe /c invocations into a single outer-quoted command string with /s', () => {
    if (process.platform !== 'win32') return
    const res = formatCmdInvocation('win32' === process.platform ? 'C:\\Windows\\system32\\cmd.exe' : 'cmd.exe', [
      '/d',
      '/c',
      'C:\\Users\\Sunghwan Yoo\\codex.CMD',
      'exec',
      '--cd',
      'C:\\Users\\Sunghwan Yoo\\scratch'
    ])
    expect(res.command).match(/cmd\.exe$/i)
    expect(res.args).toEqual([
      '/d',
      '/s',
      '/c',
      '""C:\\Users\\Sunghwan Yoo\\codex.CMD" exec --cd "C:\\Users\\Sunghwan Yoo\\scratch""'
    ])
    expect(res.windowsVerbatimArguments).toBe(true)
  })

  it('leaves cmd.exe without /c or /k untouched', () => {
    if (process.platform !== 'win32') return
    const res = formatCmdInvocation('cmd.exe', ['/d'])
    expect(res).toEqual({ command: 'cmd.exe', args: ['/d'] })
  })
})

describe('unwrapForPty', () => {
  it('does nothing on non-cmd.exe commands', () => {
    const res = unwrapForPty('claude.exe', ['--version'])
    expect(res).toEqual({ command: 'claude.exe', args: ['--version'] })
  })

  it('unwraps cmd.exe /c command and args for native pty execution on Windows', () => {
    if (process.platform !== 'win32') return
    const res = unwrapForPty('cmd.exe', [
      '/d',
      '/c',
      'C:\\Users\\Sunghwan Yoo\\codex.CMD',
      'exec',
      '--version'
    ])
    expect(res).toEqual({
      command: 'C:\\Users\\Sunghwan Yoo\\codex.CMD',
      args: ['exec', '--version']
    })
  })

  it('leaves non-batch commands (like shell builtins) under cmd.exe untouched', () => {
    if (process.platform !== 'win32') return
    const res = unwrapForPty('cmd.exe', ['/d', '/c', 'echo agentyard-pty-probe'])
    expect(res).toEqual({
      command: 'cmd.exe',
      args: ['/d', '/c', 'echo agentyard-pty-probe']
    })
  })
})

describe('which', () => {
  it('returns absolute path if file exists', () => {
    expect(which(process.execPath)).toBe(process.execPath)
  })

  it('returns null for non-existent commands', () => {
    expect(which('nonexistent_binary_xyz_12345')).toBeNull()
  })

  it('searches standard Unix bin directories even if PATH is minimal', () => {
    if (process.platform === 'win32') return
    const origPath = process.env.PATH
    try {
      process.env.PATH = '/usr/bin:/bin'
      const agyPath = join(homedir(), '.local', 'bin', 'agy')
      if (existsSync(agyPath)) {
        expect(which('agy')).toBe(agyPath)
      }
    } finally {
      process.env.PATH = origPath
    }
  })

  it('prefers Homebrew git over /usr/bin/git when PATH has /usr/bin first', () => {
    if (process.platform === 'win32') return
    const origPath = process.env.PATH
    try {
      process.env.PATH = '/usr/bin:/bin'
      const brewGit = '/opt/homebrew/bin/git'
      if (existsSync(brewGit)) {
        expect(which('git')).toBe(brewGit)
      }
    } finally {
      process.env.PATH = origPath
    }
  })

  it('caches positive lookups, invalidates on PATH change or deletion, and honors clearWhichCache', () => {
    const origPath = process.env.PATH
    const dirA = mkdtempSync(join(tmpdir(), 'which-a-'))
    const dirB = mkdtempSync(join(tmpdir(), 'which-b-'))
    const ext = process.platform === 'win32' ? '.exe' : ''
    const cmd = 'warmstart_which_cache_probe'
    const binA = join(dirA, `${cmd}${ext}`)
    const binB = join(dirB, `${cmd}${ext}`)
    try {
      clearWhichCache()
      writeFileSync(binA, '')
      chmodSync(binA, 0o755)

      process.env.PATH = dirA
      const firstHit = which(cmd)
      expect(firstHit && samePath(firstHit, binA)).toBe(true)
      // Repeated lookup hits cache and returns the same path.
      expect(which(cmd)).toBe(firstHit)

      // Changing PATH misses immediately.
      process.env.PATH = dirB
      expect(which(cmd)).toBeNull()

      // Creating a binary after a negative hit stays cached until cleared.
      writeFileSync(binB, '')
      chmodSync(binB, 0o755)
      expect(which(cmd)).toBeNull()
      clearWhichCache()
      const secondHit = which(cmd)
      expect(secondHit && samePath(secondHit, binB)).toBe(true)

      // Deleting a cached positive target invalidates immediately without clearing.
      rmSync(binB)
      expect(which(cmd)).toBeNull()
    } finally {
      if (origPath === undefined) delete process.env.PATH
      else process.env.PATH = origPath
      clearWhichCache()
      rmSync(dirA, { recursive: true, force: true })
      rmSync(dirB, { recursive: true, force: true })
    }
  })

  it('does not collide cached lookups when PATHEXT changes on Windows', () => {
    if (process.platform !== 'win32') return
    const origPath = process.env.PATH
    const origPathext = process.env.PATHEXT
    const dir = mkdtempSync(join(tmpdir(), 'which-ext-'))
    const cmd = 'warmstart_pathext_probe'
    const bin = join(dir, `${cmd}.CMD`)
    try {
      clearWhichCache()
      writeFileSync(bin, '@echo off\r\n')
      process.env.PATH = dir
      process.env.PATHEXT = '.EXE'
      expect(which(cmd)).toBeNull()
      process.env.PATHEXT = `.CMD${delimiter}.EXE`.replace(delimiter, ';')
      expect(which(cmd)).toBe(bin)
    } finally {
      if (origPath === undefined) delete process.env.PATH
      else process.env.PATH = origPath
      if (origPathext === undefined) delete process.env.PATHEXT
      else process.env.PATHEXT = origPathext
      clearWhichCache()
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe('spawnEnv', () => {
  it('strips CLAUDE and ANTHROPIC prefixed variables', () => {
    const origClaude = process.env.CLAUDE_TEST_VAR
    const origAnthropic = process.env.ANTHROPIC_API_KEY
    try {
      process.env.CLAUDE_TEST_VAR = 'strip_me'
      process.env.ANTHROPIC_API_KEY = 'strip_me_too'
      const env = spawnEnv()
      expect(env.CLAUDE_TEST_VAR).toBeUndefined()
      expect(env.ANTHROPIC_API_KEY).toBeUndefined()
    } finally {
      if (origClaude !== undefined) process.env.CLAUDE_TEST_VAR = origClaude
      else delete process.env.CLAUDE_TEST_VAR
      if (origAnthropic !== undefined) process.env.ANTHROPIC_API_KEY = origAnthropic
      else delete process.env.ANTHROPIC_API_KEY
    }
  })

  it('prepends extraDirs to PATH before system /usr/bin', () => {
    if (process.platform === 'win32') return
    const origPath = process.env.PATH
    try {
      process.env.PATH = '/usr/bin:/bin'
      const env = spawnEnv()
      const parts = (env.PATH ?? '').split(':')
      const usrBinIdx = parts.indexOf('/usr/bin')
      const brewBinIdx = parts.indexOf('/opt/homebrew/bin')
      if (brewBinIdx !== -1 && usrBinIdx !== -1) {
        expect(brewBinIdx).toBeLessThan(usrBinIdx)
      }
    } finally {
      process.env.PATH = origPath
    }
  })
})

/**
 * The search path under the key the platform actually uses.
 *
 * ⛔ Measured 2026-09-14. A Windows process started from Explorer or `cmd` carries `Path`, not
 * `PATH`; a copy of `process.env` made with `Object.entries` keeps that spelling, and the first
 * `spawnEnv` after the macOS PATH work set `env.PATH = augmentPath(env.PATH)` on that copy —
 * `PATH=''` beside the real `Path`. The child got the empty one (libuv keeps one of two keys that
 * differ only in case) and `cmd.exe` was ENOENT to every spawn. Nothing on macOS could have caught
 * it, which is why these run on every platform against a plain object rather than `process.env`.
 */
describe('the key PATH is spelled under', () => {
  it('is whatever the block already has on Windows, and PATH everywhere else', () => {
    if (process.platform === 'win32') {
      expect(pathKey({ Path: 'C:\\x' })).toBe('Path')
      expect(pathKey({ PATH: 'C:\\x' })).toBe('PATH')
      expect(pathKey({ SystemRoot: 'C:\\Windows' })).toBe('PATH')
    } else {
      expect(pathKey({ Path: '/x' })).toBe('PATH')
      expect(pathKey({ PATH: '/x' })).toBe('PATH')
    }
  })

  it('augments under that key and never adds a second spelling', () => {
    const before: Record<string, string> =
      process.platform === 'win32'
        ? { Path: 'C:\\Windows;C:\\Git\\cmd', SystemRoot: 'C:\\Windows' }
        : { PATH: '/usr/bin:/bin' }
    const after = withAugmentedPath(before)
    const keys = Object.keys(after).filter((k) => k.toUpperCase() === 'PATH')
    expect(keys).toEqual([pathKey(before)])
    // Never empty, and on Windows byte-for-byte what came in.
    const value = after[pathKey(before)] ?? ''
    expect(value.length).toBeGreaterThan(0)
    if (process.platform === 'win32') expect(after).toEqual(before)
    else expect(value.endsWith('/usr/bin:/bin')).toBe(true)
    // A copy, not an edit of the caller's object.
    expect(before).not.toBe(after)
  })

  it('spawnEnv hands a child exactly one search path, and it is not empty', () => {
    const env = spawnEnv()
    const keys = Object.keys(env).filter((k) => k.toUpperCase() === 'PATH')
    expect(keys).toHaveLength(1)
    expect(env[keys[0] ?? 'PATH']).toBe(augmentPath(process.env.PATH))
    expect((env[keys[0] ?? 'PATH'] ?? '').length).toBeGreaterThan(0)
  })

  it('collapses duplicate Windows case-variant PATH keys in withAugmentedPath', () => {
    if (process.platform !== 'win32') return
    const first = withAugmentedPath({ Path: 'C:\\Windows', PATH: '', SystemRoot: 'C:\\Windows' })
    expect(Object.keys(first).filter((k) => k.toUpperCase() === 'PATH')).toEqual(['Path'])
    expect(first.Path).toBe('C:\\Windows')

    const second = withAugmentedPath({ Path: '', PATH: 'C:\\Windows', SystemRoot: 'C:\\Windows' })
    expect(Object.keys(second).filter((k) => k.toUpperCase() === 'PATH')).toEqual(['Path'])
    expect(second.Path).toBe('C:\\Windows')
  })
})

describe('augmentPath', () => {
  it('leaves Windows PATH untouched', () => {
    if (process.platform !== 'win32') return
    expect(augmentPath('C:\\Windows;C:\\Windows\\System32')).toBe('C:\\Windows;C:\\Windows\\System32')
  })

  it('prepends extraDirs on POSIX if not already present', () => {
    if (process.platform === 'win32') return
    const augmented = augmentPath('/usr/bin:/bin')
    const parts = augmented.split(':')
    const usrBinIdx = parts.indexOf('/usr/bin')
    const brewBinIdx = parts.indexOf('/opt/homebrew/bin')
    if (brewBinIdx !== -1 && usrBinIdx !== -1) {
      expect(brewBinIdx).toBeLessThan(usrBinIdx)
    }
  })

  it('does not duplicate directories already present in PATH', () => {
    if (process.platform === 'win32') return
    const augmented = augmentPath('/opt/homebrew/bin:/usr/bin:/bin')
    const parts = augmented.split(':')
    const count = parts.filter((p) => p === '/opt/homebrew/bin').length
    expect(count).toBe(1)
  })
})