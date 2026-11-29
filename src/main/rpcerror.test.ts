import { afterEach, describe, expect, it } from 'vitest'
import { DaemonClient, isTransientSocketReset, transportFailure } from './daemon.js'

/**
 * What the operator is told when an RPC never got an answer.
 *
 * ⛔ **`TypeError: fetch failed` is three words that fit four different problems**, and the renderer
 * showed exactly those three: *"Error invoking remote method 'daemon:rpc': TypeError: fetch
 * failed"*. Reproduced on this install 2026-09-09 by stacking 40 `quality.queue` calls — `/health`
 * answered in 78s and one poll came back `ECONNRESET` — and the badge said nothing about which call
 * broke, how long it had waited, or whether `orchestratord` was down, slow or had dropped a socket.
 * Those have three different answers, and the cause was one property away the whole time.
 */
describe('a daemon call that never reached an answer', () => {
  /** How undici reports a socket the server destroyed under a live request. */
  const reset = (): unknown =>
    Object.assign(new TypeError('fetch failed'), {
      cause: Object.assign(new Error('read ECONNRESET'), { code: 'ECONNRESET' })
    })

  it('names the method, the cause and how long it waited', () => {
    const said = transportFailure('quality.queue', reset(), 78_412)
    expect(said).toContain('quality.queue')
    expect(said).toContain('ECONNRESET')
    expect(said).toContain('78s')
    // ⛔ The words that carried no information are the ones that must be gone.
    expect(said).not.toContain('fetch failed')
  })

  it('unwraps the AggregateError a refused connect arrives in', () => {
    // ⚠️ A daemon that is not running is the one case with a button next to it, and it is also the
    // one undici buries one level deeper than every other.
    const refused = Object.assign(new TypeError('fetch failed'), {
      cause: new AggregateError([Object.assign(new Error('connect ECONNREFUSED'), { code: 'ECONNREFUSED' })])
    })
    expect(transportFailure('task.list', refused, 12)).toContain('ECONNREFUSED')
  })

  it('reports a timeout by its own code rather than as a lost connection', () => {
    const timedOut = Object.assign(new TypeError('fetch failed'), {
      cause: Object.assign(new Error('Headers Timeout Error'), { code: 'UND_ERR_HEADERS_TIMEOUT' })
    })
    const said = transportFailure('quality.queue', timedOut, 300_000)
    expect(said).toContain('UND_ERR_HEADERS_TIMEOUT')
    expect(said).toContain('300s')
  })

  it('falls back to the cause’s own words, and never invents a diagnosis', () => {
    const odd = Object.assign(new TypeError('fetch failed'), { cause: new Error('socket hang up') })
    expect(transportFailure('task.list', odd, 900)).toContain('socket hang up')
    // Nothing to unwrap at all: report the throw itself rather than guessing at a code.
    expect(transportFailure('task.list', new TypeError('fetch failed'), 900)).toContain('fetch failed')
  })

  it('recognises transient socket resets apart from connection refusals', () => {
    expect(isTransientSocketReset(reset())).toBe(true)
    expect(
      isTransientSocketReset(
        Object.assign(new TypeError('fetch failed'), {
          cause: Object.assign(new Error('other side closed'), { code: 'UND_ERR_SOCKET' })
        })
      )
    ).toBe(true)
    expect(
      isTransientSocketReset(
        Object.assign(new TypeError('fetch failed'), {
          cause: new AggregateError([Object.assign(new Error('connect ECONNREFUSED'), { code: 'ECONNREFUSED' })])
        })
      )
    ).toBe(false)
    expect(isTransientSocketReset(new Error('plain error'))).toBe(false)
  })
})

describe('DaemonClient attachment retry and HTTP error reporting', () => {
  const realFetch = globalThis.fetch

  afterEach(() => {
    globalThis.fetch = realFetch
  })

  function clientWithStubFetch(impl: () => Promise<Response>): DaemonClient {
    globalThis.fetch = impl
    const client = new DaemonClient()
    ;(client as unknown as { endpoint: { pid: number; port: number; token: string; version: string; startedAt: number } }).endpoint = {
      pid: 1,
      port: 9999,
      token: 'tok',
      version: 'test',
      startedAt: 0
    }
    return client
  }

  it('retries attachment.create once after a transient ECONNRESET and succeeds', async () => {
    let calls = 0
    const client = clientWithStubFetch(async () => {
      calls += 1
      if (calls === 1) {
        throw Object.assign(new TypeError('fetch failed'), {
          cause: Object.assign(new Error('read ECONNRESET'), { code: 'ECONNRESET' })
        })
      }
      return new Response(JSON.stringify({ id: 1, ok: true, result: { id: 'att-1', bytes: 4 } }), {
        status: 200,
        headers: { 'content-type': 'application/json' }
      })
    })

    const result = await client.rpc('attachment.create', { dataBase64: 'AAAA', mediaType: 'image/png' })
    expect(calls).toBe(2)
    expect(result).toEqual({ id: 'att-1', bytes: 4 })
  })

  it('does not retry non-idempotent task mutations after ECONNRESET', async () => {
    let calls = 0
    const client = clientWithStubFetch(async () => {
      calls += 1
      throw Object.assign(new TypeError('fetch failed'), {
        cause: Object.assign(new Error('read ECONNRESET'), { code: 'ECONNRESET' })
      })
    })

    await expect(client.rpc('task.create', { title: 'x' })).rejects.toThrow(/ECONNRESET/)
    expect(calls).toBe(1)
  })

  it('surfaces the daemon JSON error message on HTTP 413 instead of throwing bare status text', async () => {
    let calls = 0
    const client = clientWithStubFetch(async () => {
      calls += 1
      return new Response(JSON.stringify({ error: 'request too large (limit is 16 MB)' }), {
        status: 413,
        headers: { 'content-type': 'application/json' }
      })
    })

    await expect(client.rpc('attachment.create', { dataBase64: 'AAAA', mediaType: 'image/png' })).rejects.toThrow(
      'request too large (limit is 16 MB)'
    )
    expect(calls).toBe(1)
  })
})
