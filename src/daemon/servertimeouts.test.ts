import { createServer } from 'node:http'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { applyLoopbackTimeouts, MAX_BODY_BYTES } from './server.js'

/**
 * The loopback listener's socket reapers.
 *
 * ⛔ **Reproduced on this install 2026-09-09.** `orchestratord` is single-threaded and every RPC
 * handler is synchronous `node:sqlite` work, so a heavy read blocks the event loop — and node's
 * reapers are timers, which do not fire *during* a block, they fire in a batch the instant it
 * clears. Stacking 40 `quality.queue` calls made `/health` answer in **78s**, and one poll came back
 * `TypeError: fetch failed` / `ECONNRESET`: node's 5s `keepAliveTimeout` had elapsed on a socket
 * whose client — told `Keep-Alive: timeout=5` and subtracting its own safety margin — believed it
 * was still reusable, so the request went out onto a socket the server destroyed the moment it could
 * run a timer again. The work had succeeded; only the answer was thrown away.
 */
describe('the loopback listener’s timeouts', () => {
  it('keeps a socket alive longer than any client will hold one idle', () => {
    const server = createServer()
    try {
      // Node's default is 5s, which is *shorter* than a client's idle window rather than longer.
      expect(server.keepAliveTimeout).toBe(5_000)
      applyLoopbackTimeouts(server)
      expect(server.keepAliveTimeout).toBeGreaterThanOrEqual(60_000)
    } finally {
      server.close()
    }
  })

  it('disables the header and request reapers, which here can only fire on our own slowness', () => {
    // ⛔ They exist to stop a hostile client dribbling a request to hold a socket. This server is
    // bound to 127.0.0.1 behind a bearer token and its only client is our own main process, so the
    // sole thing they ever caught was a daemon that was busy — and what they did about it was
    // destroy the connection carrying the answer.
    const server = createServer()
    try {
      applyLoopbackTimeouts(server)
      expect(server.headersTimeout).toBe(0)
      expect(server.requestTimeout).toBe(0)
    } finally {
      server.close()
    }
  })

  it('is not offered to anything reachable from a network', async () => {
    // ⚠️ The remote listener is reachable from a tailnet and keeps node's defaults. This asserts the
    // boundary by name: a future `applyLoopbackTimeouts` call in `remote/` should fail this.
    const remote = await import('./remote/server.js')
    expect(Object.keys(remote)).not.toContain('applyLoopbackTimeouts')
    const source = await import('node:fs').then((fs) =>
      fs.readFileSync(new URL('./remote/server.ts', import.meta.url), 'utf8')
    )
    expect(source).not.toContain('applyLoopbackTimeouts')
  })
})

describe('loopback RPC body limit and 413 handling', () => {
  it('accepts a 5 MB attachment upload without hitting the old 4 MB socket reset, and answers > MAX_BODY_BYTES with 413 JSON instead of ECONNRESET', async () => {
    const prevDataDir = process.env.WARMSTART_DATA_DIR
    const dir = mkdtempSync(join(tmpdir(), 'agentyard-serverbody-'))
    process.env.WARMSTART_DATA_DIR = dir
    const db = await import('./db.js')
    const { startServer } = await import('./server.js')
    db.openDb(join(dir, 'serverbody.db'))
    const token = 'test-loopback-token'
    const daemon = await startServer(token, { version: 'test', startedAt: Date.now() })
    try {
      // 1. A 5 MB JSON payload (previously > 4 MB -> req.destroy() -> ECONNRESET) parses cleanly.
      const fiveMbRes = await fetch(`http://127.0.0.1:${daemon.port}/rpc`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
        body: JSON.stringify({ id: 1, method: 'attachment.create', params: { dataBase64: 'A'.repeat(5 * 1024 * 1024), mediaType: 'image/png' } })
      })
      expect(fiveMbRes.status).toBe(200)
      const fiveMbBody = (await fiveMbRes.json()) as { ok: boolean; error?: { message: string } }
      // Base64 of 'AAAA...' fails PNG/bytes magic or succeeds as file, either way the RPC reached the handler.
      expect(typeof fiveMbBody.ok).toBe('boolean')

      // 2. An oversized body past MAX_BODY_BYTES returns HTTP 413 JSON cleanly rather than ECONNRESET.
      const overRes = await fetch(`http://127.0.0.1:${daemon.port}/rpc`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
        body: JSON.stringify({ id: 2, method: 'attachment.create', params: { dataBase64: 'A'.repeat(MAX_BODY_BYTES + 4096), mediaType: 'image/png' } })
      })
      expect(overRes.status).toBe(413)
      const overBody = (await overRes.json()) as { error?: string }
      expect(overBody.error).toContain('request too large')
    } finally {
      daemon.server.closeAllConnections()
      await daemon.close()
      db.closeDb()
      if (prevDataDir === undefined) delete process.env.WARMSTART_DATA_DIR
      else process.env.WARMSTART_DATA_DIR = prevDataDir
      try { rmSync(dir, { recursive: true, force: true }) } catch { /* Windows file locks */ }
    }
  })
})
