import { IPC, type AgentyardApi } from '@shared/ipc'
import type { RpcMethod, RpcParams, RpcResult } from '@shared/protocol'

type Unlisten = () => void | Promise<void>

export interface TauriTransport {
  invoke<T>(command: string, args?: Record<string, unknown>): Promise<T>
  /** Delivers the payload from a Tauri event envelope. */
  listen<T>(event: string, handler: (payload: T) => void): Promise<Unlisten>
}

interface TauriInternals {
  invoke?: TauriTransport['invoke']
  transformCallback?<T>(handler: (event: { payload: T }) => void): number
  unregisterCallback?(id: number): void
}

interface BridgeWindow {
  agentyard?: AgentyardApi
  __TAURI_INTERNALS__?: TauriInternals
  __TAURI_EVENT_PLUGIN_INTERNALS__?: {
    unregisterListener(event: string, id: number): void
  }
}

function currentWindow(): BridgeWindow | undefined {
  return typeof window === 'undefined' ? undefined : window
}

export function isTauriRuntime(win = currentWindow()): win is BridgeWindow & {
  __TAURI_INTERNALS__: TauriInternals & { invoke: TauriTransport['invoke'] }
} {
  return typeof win?.__TAURI_INTERNALS__?.invoke === 'function'
}

function nativeTransport(win = currentWindow()): TauriTransport {
  if (!isTauriRuntime(win)) throw new Error('Tauri IPC is unavailable')
  const internals = win.__TAURI_INTERNALS__

  return {
    invoke: (command, args) => internals.invoke(command, args),
    async listen<T>(event: string, handler: (payload: T) => void) {
      const eventPlugin = win.__TAURI_EVENT_PLUGIN_INTERNALS__
      if (!eventPlugin || !internals.transformCallback || !internals.unregisterCallback) {
        throw new Error('Tauri event IPC is unavailable')
      }
      // The Tauri 2 event plugin pairs a JS callback id with a distinct Rust listener id.
      const callbackId = internals.transformCallback<T>(({ payload }) => handler(payload))
      let eventId: number
      try {
        eventId = await internals.invoke<number>('plugin:event|listen', {
          event,
          target: { kind: 'Any' },
          handler: callbackId
        })
      } catch (error) {
        internals.unregisterCallback(callbackId)
        throw error
      }
      return async () => {
        eventPlugin.unregisterListener(event, eventId)
        await internals.invoke('plugin:event|unlisten', { event, eventId })
      }
    }
  }
}

export function createTauriAgentyardApi(transport: TauriTransport = nativeTransport()): AgentyardApi {
  function reportFailure(operation: string): void {
    console.warn(`Tauri bridge failed to ${operation}`)
  }

  interface ChannelEntry {
    listeners: Set<(payload: unknown) => void>
    registration: Promise<Unlisten | void>
    disposed: boolean
  }
  const channels = new Map<string, ChannelEntry>()

  function subscribe<T>(event: string, handler: (payload: T) => void, ready?: () => Promise<void>): () => void {
    const listener = handler as (payload: unknown) => void
    let entry = channels.get(event)
    if (!entry) {
      const created: ChannelEntry = {
        listeners: new Set(),
        registration: Promise.resolve(),
        disposed: false
      }
      created.registration = transport.listen<unknown>(event, (payload) => {
        if (created.disposed) return
        for (const fn of [...created.listeners]) fn(payload)
      }).catch(() => {
        if (channels.get(event) === created) channels.delete(event)
        reportFailure(`listen for ${event}`)
      })
      channels.set(event, created)
      entry = created
    }
    const active = entry
    active.listeners.add(listener)
    let removed = false

    if (ready) {
      active.registration.then((unlisten) => {
        if (unlisten && !removed && !active.disposed) return ready()
      }).catch(() => reportFailure(`signal readiness for ${event}`))
    }

    return () => {
      if (removed) return
      removed = true
      active.listeners.delete(listener)
      if (active.listeners.size === 0 && !active.disposed) {
        active.disposed = true
        if (channels.get(event) === active) channels.delete(event)
        active.registration.then((unlisten) => unlisten?.()).catch(() => reportFailure(`unlisten from ${event}`))
      }
    }
  }

  let zoomFactor = 1
  let zoomWasSet = false
  const clampZoom = (factor: number): number => Math.max(0.25, Math.min(5, factor))
  transport.invoke<number>('get_zoom_factor').then((factor) => {
    if (!zoomWasSet && Number.isFinite(factor)) zoomFactor = clampZoom(factor)
  }).catch(() => reportFailure('read the zoom factor'))

  return {
    onQuitConfirmation: (handler) => subscribe(IPC.quitConfirmation, handler, () =>
      transport.invoke<void>('signal_quit_ready')
    ),
    answerQuitConfirmation(id, choice) {
      transport.invoke<boolean>('answer_quit_confirmation', { id, choice })
        .catch(() => reportFailure('answer the quit confirmation'))
    },
    getAppInfo: () => transport.invoke('get_app_info'),
    getPowerAction: () => transport.invoke('get_power_action'),
    armPowerAction: (action) => transport.invoke('arm_power_action', { action }),
    cancelPowerAction: () => transport.invoke('cancel_power_action'),
    onPowerAction: (handler) => subscribe(IPC.powerPush, handler),
    getUpdateStatus: () => transport.invoke('get_update_status'),
    showDownloadedUpdate: () => transport.invoke('show_downloaded_update'),
    onUpdateStatus: (handler) => subscribe(IPC.updatePush, handler),
    daemonStatus: () => transport.invoke('daemon_status'),
    startDaemon: () => transport.invoke('start_daemon'),
    rpc: <M extends RpcMethod>(method: M, params?: RpcParams<M>, targetId?: string) =>
      transport.invoke<RpcResult<M>>('rpc', { method, params, targetId }),
    onDaemonStatus: (handler) => subscribe(IPC.statusPush, handler),
    onDaemonEvent: (handler) => subscribe(IPC.eventPush, handler),
    getUiSettings: () => transport.invoke('get_ui_settings'),
    setUiSettings: (patch) => transport.invoke('set_ui_settings', { patch }),
    setZoomFactor(factor) {
      if (Number.isNaN(factor)) return
      zoomWasSet = true
      zoomFactor = clampZoom(factor)
      transport.invoke<number>('set_zoom_factor', { factor: zoomFactor })
        .catch(() => reportFailure('set the zoom factor'))
    },
    getZoomFactor: () => zoomFactor,
    pickFolders: () => transport.invoke('pick_folders'),
    notify: (request) => transport.invoke('notify', { request }),
    onNotificationActivate: (handler) => subscribe<{ taskId: string; targetId: string }>(
      IPC.notificationActivate, ({ taskId, targetId }) => handler(taskId, targetId)
    ),
    getTargets: () => transport.invoke('get_targets'),
    onTargets: (handler) => subscribe(IPC.targetsPush, handler),
    selectTarget: (id) => transport.invoke('select_target', { id }),
    pairRemote: (request) => transport.invoke('pair_remote', { request }),
    forgetRemote: (id) => transport.invoke('forget_remote', { id }),
    onBackgroundEvent: (handler) => subscribe(IPC.backgroundEventPush, handler)
  }
}

export function installTauriAgentyardBridge(win = currentWindow(), transport?: TauriTransport): void {
  if (isTauriRuntime(win) && win.agentyard === undefined) {
    win.agentyard = createTauriAgentyardApi(transport ?? nativeTransport(win))
  }
}

export function hasTauriWindowControls(win = currentWindow()): boolean {
  if (!isTauriRuntime(win)) return false
  const ua = typeof navigator !== 'undefined' ? navigator.userAgent : ''
  return !/\bLinux\b/i.test(ua)
}

export function tauriWindowControls(win = currentWindow()): {
  minimize: () => Promise<void>
  toggleMaximize: () => Promise<boolean>
  close: () => Promise<void>
  isMaximized: () => Promise<boolean>
} | null {
  if (!isTauriRuntime(win)) return null
  const invoke = win.__TAURI_INTERNALS__.invoke
  return {
    minimize: () => invoke<void>('window_minimize'),
    toggleMaximize: () => invoke<boolean>('window_toggle_maximize'),
    close: () => invoke<void>('window_close'),
    isMaximized: () => invoke<boolean>('window_is_maximized')
  }
}

let sessionStreamInterestCount = 0

/**
 * Ref-counted signal telling the Tauri host whether a pane displaying live
 * `session.data` or `session.stream` events is mounted. No-op outside Tauri.
 */
export function acquireTauriSessionStreamInterest(win = currentWindow()): () => void {
  if (!isTauriRuntime(win)) return () => {}
  const invoke = win.__TAURI_INTERNALS__.invoke
  sessionStreamInterestCount += 1
  if (sessionStreamInterestCount === 1) {
    invoke<void>('set_session_stream_interest', { enabled: true }).catch(() => {})
  }
  let released = false
  return () => {
    if (released) return
    released = true
    sessionStreamInterestCount = Math.max(0, sessionStreamInterestCount - 1)
    if (sessionStreamInterestCount === 0) {
      invoke<void>('set_session_stream_interest', { enabled: false }).catch(() => {})
    }
  }
}
