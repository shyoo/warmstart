import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  DEFAULT_UI_SETTINGS,
  type AgentyardApi,
  type AppInfo,
  type AppUpdateState,
  type DaemonUiStatus,
  type PowerActionState,
  type QuitConfirmationRequest,
  type TargetsState
} from '@shared/ipc'
import type { DaemonEvent } from '@shared/protocol'
import {
  acquireTauriSessionStreamInterest,
  createTauriAgentyardApi,
  installTauriAgentyardBridge,
  isTauriRuntime,
  type TauriTransport
} from './tauri-bridge'

function fakeTransport() {
  const invoke = vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>()
    .mockResolvedValue(1)
  const unlisten = vi.fn<() => void | Promise<void>>()
  const listen = vi.fn<(event: string, handler: (payload: unknown) => void) => Promise<typeof unlisten>>()
    .mockResolvedValue(unlisten)
  const transport: TauriTransport = {
    invoke: <T>(command: string, args?: Record<string, unknown>) => invoke(command, args) as Promise<T>,
    listen: <T>(event: string, handler: (payload: T) => void) =>
      listen(event, (payload) => handler(payload as T))
  }
  return { transport, invoke, listen, unlisten }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => { resolve = done })
  return { promise, resolve }
}

const appInfo: AppInfo = { name: 'Warmstart', version: '1.0.0', platform: 'win32' }
const power: PowerActionState = { available: ['sleep'], action: 'sleep', dueAt: 100, error: null }
const update: AppUpdateState = {
  phase: 'idle', currentVersion: '1.0.0', version: null, assetName: null,
  downloadedBytes: 0, totalBytes: null, message: null
}
const status: DaemonUiStatus = { state: 'starting' }
const targets: TargetsState = { active: 'local', targets: [], canStoreCredentials: false }
const quit: QuitConfirmationRequest = {
  id: 42, options: { title: 'Quit Warmstart?', message: 'The fleet is busy.', actions: [{ label: 'Cancel' }] }
}
const daemonEvent: DaemonEvent = { type: 'session.data', sessionId: 'session-1', data: 'output' }
const uiPatch = { theme: 'dark' } as const
const pairing = { address: 'https://remote.example', code: 'example-code', label: 'Desktop' }
const notification = { title: 'Done', body: 'Task finished', taskId: 't42', targetId: 'desktop' }

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('Tauri commands', () => {
  it.each([
    ['get_app_info', (api: AgentyardApi) => api.getAppInfo(), undefined, appInfo],
    ['get_power_action', (api: AgentyardApi) => api.getPowerAction(), undefined, power],
    ['arm_power_action', (api: AgentyardApi) => api.armPowerAction('sleep'), { action: 'sleep' }, power],
    ['cancel_power_action', (api: AgentyardApi) => api.cancelPowerAction(), undefined, { ...power, action: null, dueAt: null }],
    ['get_update_status', (api: AgentyardApi) => api.getUpdateStatus(), undefined, update],
    ['show_downloaded_update', (api: AgentyardApi) => api.showDownloadedUpdate(), undefined, false],
    ['daemon_status', (api: AgentyardApi) => api.daemonStatus(), undefined, status],
    ['start_daemon', (api: AgentyardApi) => api.startDaemon(), undefined, status],
    ['rpc', (api: AgentyardApi) => api.rpc('task.get', { id: 'task-1' }, 'desktop'),
      { method: 'task.get', params: { id: 'task-1' }, targetId: 'desktop' }, null],
    ['rpc', (api: AgentyardApi) => api.rpc('project.list'),
      { method: 'project.list', params: undefined, targetId: undefined }, []],
    ['get_ui_settings', (api: AgentyardApi) => api.getUiSettings(), undefined, DEFAULT_UI_SETTINGS],
    ['set_ui_settings', (api: AgentyardApi) => api.setUiSettings(uiPatch), { patch: uiPatch },
      { ...DEFAULT_UI_SETTINGS, ...uiPatch }],
    ['pick_folders', (api: AgentyardApi) => api.pickFolders(), undefined, ['C:/projects/Warmstart']],
    ['notify', (api: AgentyardApi) => api.notify(notification), { request: notification }, true],
    ['get_targets', (api: AgentyardApi) => api.getTargets(), undefined, targets],
    ['select_target', (api: AgentyardApi) => api.selectTarget('desktop'), { id: 'desktop' },
      { ...targets, active: 'desktop' }],
    ['pair_remote', (api: AgentyardApi) => api.pairRemote(pairing), { request: pairing }, targets],
    ['forget_remote', (api: AgentyardApi) => api.forgetRemote('desktop'), { id: 'desktop' }, targets]
  ] as const)('dispatches %s and returns its result', async (command, call, args, result) => {
    const { transport, invoke } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    invoke.mockResolvedValueOnce(result)
    expect(await call(api)).toBe(result)
    expect(invoke).toHaveBeenLastCalledWith(command, args)
  })

  it('passes command rejections to the async caller', async () => {
    const { transport, invoke } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    invoke.mockRejectedValueOnce('Pairing is unavailable')
    await expect(api.pairRemote(pairing)).rejects.toBe('Pairing is unavailable')
  })

  it('sends the quit answer with a void return', () => {
    const { transport, invoke } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    expect(api.answerQuitConfirmation(42, 1)).toBeUndefined()
    expect(invoke).toHaveBeenLastCalledWith('answer_quit_confirmation', { id: 42, choice: 1 })
  })

  it('starts at 1 and seeds the synchronous zoom cache from Tauri', async () => {
    const { transport, invoke } = fakeTransport()
    const seed = deferred<number>()
    invoke.mockReturnValueOnce(seed.promise)
    const api = createTauriAgentyardApi(transport)
    expect(invoke).toHaveBeenCalledWith('get_zoom_factor', undefined)
    expect(api.getZoomFactor()).toBe(1)
    seed.resolve(1.5)
    await seed.promise
    expect(api.getZoomFactor()).toBe(1.5)
  })

  it.each([[0.1, 0.25], [1.5, 1.5], [10, 5]])('sets zoom %s to %s before the native reply', (factor, expected) => {
    const { transport, invoke } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    expect(api.setZoomFactor(factor)).toBeUndefined()
    expect(api.getZoomFactor()).toBe(expected)
    expect(invoke).toHaveBeenLastCalledWith('set_zoom_factor', { factor: expected })
  })

  it('keeps a newer zoom change when the seed arrives late', async () => {
    const { transport, invoke } = fakeTransport()
    const seed = deferred<number>()
    invoke.mockReturnValueOnce(seed.promise)
    const api = createTauriAgentyardApi(transport)
    api.setZoomFactor(2)
    seed.resolve(1.5)
    await seed.promise
    expect(api.getZoomFactor()).toBe(2)
  })

  it('keeps the default when the zoom seed fails and handles void-command failures', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const { transport, invoke } = fakeTransport()
    invoke.mockRejectedValueOnce('zoom unavailable')
    const api = createTauriAgentyardApi(transport)
    invoke.mockRejectedValueOnce('answer unavailable')
    api.answerQuitConfirmation(42, 0)
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2))
    expect(api.getZoomFactor()).toBe(1)
  })
})

describe('Tauri events', () => {
  type Subscribe = (api: AgentyardApi, handler: (...args: unknown[]) => void) => () => void

  it.each([
    ['app:quit-confirmation', (api, handler) => api.onQuitConfirmation(handler), quit, [quit]],
    ['power:push', (api, handler) => api.onPowerAction(handler), power, [power]],
    ['app:update-push', (api, handler) => api.onUpdateStatus(handler), update, [update]],
    ['daemon:status-push', (api, handler) => api.onDaemonStatus(handler), status, [status]],
    ['daemon:event-push', (api, handler) => api.onDaemonEvent(handler), daemonEvent, [daemonEvent]],
    ['ui:notification-activate', (api, handler) => api.onNotificationActivate(handler),
      { taskId: 't42', targetId: 'desktop' }, ['t42', 'desktop']],
    ['target:push', (api, handler) => api.onTargets(handler), targets, [targets]],
    ['target:background-event', (api, handler) => api.onBackgroundEvent(handler),
      { targetId: 'local', label: 'This computer', event: daemonEvent },
      [{ targetId: 'local', label: 'This computer', event: daemonEvent }]]
  ] satisfies [string, Subscribe, unknown, unknown[]][])('registers, delivers and removes %s', async (event, subscribe, payload, args) => {
    const { transport, listen, unlisten } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    const handler = vi.fn()
    const dispose = subscribe(api, handler)
    expect(listen).toHaveBeenCalledExactlyOnceWith(event, expect.any(Function))
    const deliver = listen.mock.calls[0]?.[1]
    if (!deliver) throw new Error('Expected a registered listener')
    await Promise.resolve()
    deliver(payload)
    expect(handler).toHaveBeenCalledExactlyOnceWith(...args)
    dispose()
    dispose()
    deliver(payload)
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1))
    expect(handler).toHaveBeenCalledTimes(1)
  })

  it('signals quit readiness after the listener is registered', async () => {
    const { transport, invoke, listen, unlisten } = fakeTransport()
    const registration = deferred<typeof unlisten>()
    listen.mockReturnValueOnce(registration.promise)
    const api = createTauriAgentyardApi(transport)
    const dispose = api.onQuitConfirmation(vi.fn())
    expect(invoke).not.toHaveBeenCalledWith('signal_quit_ready', undefined)
    registration.resolve(unlisten)
    await vi.waitFor(() => expect(invoke).toHaveBeenLastCalledWith('signal_quit_ready', undefined))
    dispose()
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1))
  })

  it('suppresses delivery and quit readiness when disposed before registration resolves', async () => {
    const { transport, invoke, listen, unlisten } = fakeTransport()
    const registration = deferred<typeof unlisten>()
    listen.mockReturnValueOnce(registration.promise)
    const api = createTauriAgentyardApi(transport)
    const handler = vi.fn()
    const dispose = api.onQuitConfirmation(handler)
    dispose()
    dispose()
    listen.mock.calls[0]?.[1](quit)
    expect(handler).not.toHaveBeenCalled()
    expect(unlisten).not.toHaveBeenCalled()
    registration.resolve(unlisten)
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1))
    expect(invoke).not.toHaveBeenCalledWith('signal_quit_ready', undefined)
  })

  it('handles rejected registration and asynchronous unlisten', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const { transport, invoke, listen, unlisten } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    listen.mockRejectedValueOnce('registration failed')
    api.onQuitConfirmation(vi.fn())()
    unlisten.mockRejectedValueOnce('cleanup failed')
    api.onTargets(vi.fn())()
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(2))
    expect(unlisten).toHaveBeenCalledTimes(1)
    expect(invoke).not.toHaveBeenCalledWith('signal_quit_ready', undefined)
  })
})

describe('Tauri bridge installation', () => {
  function nativeWindow() {
    const { transport, invoke } = fakeTransport()
    const transformCallback = vi.fn<(handler: (event: { payload: unknown }) => void) => number>()
      .mockReturnValue(21)
    const unregisterCallback = vi.fn()
    const unregisterListener = vi.fn()
    const win: NonNullable<Parameters<typeof installTauriAgentyardBridge>[0]> = {
      __TAURI_INTERNALS__: {
        invoke: transport.invoke,
        transformCallback: <T>(handler: (event: { payload: T }) => void) =>
          transformCallback(({ payload }) => handler({ payload: payload as T })),
        unregisterCallback
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener }
    }
    return { win, invoke, transformCallback, unregisterCallback, unregisterListener }
  }

  it('detects the invoke function and defaults to the current window', () => {
    expect(isTauriRuntime()).toBe(false)
    expect(isTauriRuntime({ __TAURI_INTERNALS__: {} })).toBe(false)
    const { transport } = fakeTransport()
    expect(isTauriRuntime({ __TAURI_INTERNALS__: { invoke: transport.invoke } })).toBe(true)
    const { win } = nativeWindow()
    expect(isTauriRuntime(win)).toBe(true)
    vi.stubGlobal('window', win)
    expect(isTauriRuntime()).toBe(true)
  })

  it('skips absent and non-Tauri windows even with an injected transport', () => {
    const { transport, invoke } = fakeTransport()
    const win = {}
    installTauriAgentyardBridge(undefined, transport)
    installTauriAgentyardBridge(win, transport)
    expect(win).not.toHaveProperty('agentyard')
    expect(invoke).not.toHaveBeenCalled()
  })

  it('preserves an existing preload bridge even on a Tauri window', () => {
    const { win, invoke } = nativeWindow()
    const preload = createTauriAgentyardApi(fakeTransport().transport)
    Object.defineProperty(win, 'agentyard', { value: preload, writable: false })
    installTauriAgentyardBridge(win)
    expect(win.agentyard).toBe(preload)
    expect(invoke).not.toHaveBeenCalled()
  })

  it('installs once with an injected transport', async () => {
    const { win, invoke: nativeInvoke } = nativeWindow()
    const { transport, invoke } = fakeTransport()
    invoke.mockResolvedValueOnce(1.75)
    installTauriAgentyardBridge(win, transport)
    const installed = win.agentyard
    expect(installed?.getZoomFactor()).toBe(1)
    installTauriAgentyardBridge(win, transport)
    expect(win.agentyard).toBe(installed)
    expect(invoke).toHaveBeenCalledExactlyOnceWith('get_zoom_factor', undefined)
    expect(nativeInvoke).not.toHaveBeenCalled()
    await vi.waitFor(() => expect(installed?.getZoomFactor()).toBe(1.75))
  })

  it('uses the supplied window for native invoke, event envelopes and plugin cleanup', async () => {
    const { win, invoke, transformCallback, unregisterListener } = nativeWindow()
    installTauriAgentyardBridge(win)
    const api = win.agentyard
    if (!api) throw new Error('Expected the bridge to be installed')
    invoke.mockResolvedValueOnce(appInfo)
    expect(await api.getAppInfo()).toBe(appInfo)

    invoke.mockResolvedValueOnce(83)
    const handler = vi.fn()
    const dispose = api.onDaemonStatus(handler)
    expect(invoke).toHaveBeenLastCalledWith('plugin:event|listen', {
      event: 'daemon:status-push', target: { kind: 'Any' }, handler: 21
    })
    expect(transformCallback).toHaveBeenCalledTimes(1)
    transformCallback.mock.calls[0]?.[0]({ payload: status })
    expect(handler).toHaveBeenCalledExactlyOnceWith(status)
    dispose()
    await vi.waitFor(() => {
      expect(unregisterListener).toHaveBeenCalledExactlyOnceWith('daemon:status-push', 83)
      expect(invoke).toHaveBeenLastCalledWith('plugin:event|unlisten', { event: 'daemon:status-push', eventId: 83 })
    })
  })

  it('releases the JS callback when Tauri rejects native listener registration', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const { win, invoke, unregisterCallback, unregisterListener } = nativeWindow()
    vi.stubGlobal('window', win)
    const api = createTauriAgentyardApi()
    invoke.mockRejectedValueOnce('listener registration failed')
    api.onTargets(vi.fn())()
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1))
    expect(unregisterCallback).toHaveBeenCalledExactlyOnceWith(21)
    expect(unregisterListener).not.toHaveBeenCalled()
  })

  it('multiplexes multiple subscribers on one Tauri event channel', async () => {
    const { transport, listen, unlisten } = fakeTransport()
    const api = createTauriAgentyardApi(transport)
    const first = vi.fn()
    const second = vi.fn()
    const disposeFirst = api.onDaemonEvent(first)
    const disposeSecond = api.onDaemonEvent(second)
    expect(listen).toHaveBeenCalledTimes(1)
    const deliver = listen.mock.calls[0]?.[1]
    if (!deliver) throw new Error('Expected a registered listener')
    await Promise.resolve()
    deliver(daemonEvent)
    expect(first).toHaveBeenCalledExactlyOnceWith(daemonEvent)
    expect(second).toHaveBeenCalledExactlyOnceWith(daemonEvent)

    disposeFirst()
    await Promise.resolve()
    expect(unlisten).not.toHaveBeenCalled()
    deliver(daemonEvent)
    expect(first).toHaveBeenCalledTimes(1)
    expect(second).toHaveBeenCalledTimes(2)

    disposeSecond()
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1))
  })

  it('ref-counts session stream interest only on Tauri runtimes', () => {
    const noop = acquireTauriSessionStreamInterest({})
    noop()

    const { win, invoke } = nativeWindow()
    const relA = acquireTauriSessionStreamInterest(win)
    expect(invoke).toHaveBeenCalledExactlyOnceWith('set_session_stream_interest', { enabled: true })
    const relB = acquireTauriSessionStreamInterest(win)
    expect(invoke).toHaveBeenCalledTimes(1)
    relA()
    relA()
    expect(invoke).toHaveBeenCalledTimes(1)
    relB()
    expect(invoke).toHaveBeenLastCalledWith('set_session_stream_interest', { enabled: false })
  })
})
