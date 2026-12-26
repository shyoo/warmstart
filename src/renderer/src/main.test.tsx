import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentyardApi } from '@shared/ipc'

const renderMock = vi.fn()
const createRootMock = vi.fn(() => ({ render: renderMock }))

vi.mock('react-dom/client', () => ({
  createRoot: createRootMock
}))
vi.mock('./Root', () => ({
  Root: () => null
}))
vi.mock('./components/ConfirmationHost', () => ({
  ConfirmationHost: () => null
}))

function fakeElement(): HTMLElement {
  return { id: 'root' } as unknown as HTMLElement
}

describe('renderer bootstrap', () => {
  beforeEach(() => {
    renderMock.mockReset()
    createRootMock.mockClear()
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
  })

  it('installs window.agentyard before mounting under a simulated Tauri runtime', async () => {
    const invoke = vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>()
      .mockResolvedValue(1)
    const tauriWindow: {
      agentyard?: AgentyardApi
      __TAURI_INTERNALS__: {
        invoke: typeof invoke
      }
    } = {
      __TAURI_INTERNALS__: { invoke }
    }
    vi.stubGlobal('window', tauriWindow)

    let bridgeAtCreateRoot: AgentyardApi | undefined
    let bridgeAtRender: AgentyardApi | undefined
    createRootMock.mockImplementationOnce(() => {
      bridgeAtCreateRoot = tauriWindow.agentyard
      return { render: renderMock }
    })
    renderMock.mockImplementationOnce(() => {
      bridgeAtRender = tauriWindow.agentyard
    })

    const { bootstrapRenderer } = await import('./main')
    const rootEl = fakeElement()
    bootstrapRenderer(rootEl)

    expect(tauriWindow.agentyard).toBeDefined()
    expect(bridgeAtCreateRoot).toBe(tauriWindow.agentyard)
    expect(bridgeAtRender).toBe(tauriWindow.agentyard)
    expect(createRootMock).toHaveBeenCalledExactlyOnceWith(rootEl)
    expect(invoke).toHaveBeenCalledWith('get_zoom_factor', undefined)
  })

  it('leaves Electron preload window.agentyard untouched even if Tauri internals exist', async () => {
    const invoke = vi.fn()
    const preloadApi = { getAppInfo: vi.fn() } as unknown as AgentyardApi
    const electronWindow = {
      agentyard: preloadApi,
      __TAURI_INTERNALS__: { invoke }
    }
    vi.stubGlobal('window', electronWindow)

    const { bootstrapRenderer } = await import('./main')
    const rootEl = fakeElement()
    bootstrapRenderer(rootEl)

    expect(electronWindow.agentyard).toBe(preloadApi)
    expect(invoke).not.toHaveBeenCalled()
    expect(createRootMock).toHaveBeenCalledExactlyOnceWith(rootEl)
    expect(renderMock).toHaveBeenCalledTimes(1)
  })

  it('does not install window.agentyard outside Tauri and throws when #root is missing', async () => {
    const browserWindow: { agentyard?: AgentyardApi } = {}
    vi.stubGlobal('window', browserWindow)

    const { bootstrapRenderer } = await import('./main')
    const rootEl = fakeElement()
    bootstrapRenderer(rootEl)

    expect(browserWindow.agentyard).toBeUndefined()
    expect(createRootMock).toHaveBeenCalledTimes(1)
    expect(renderMock).toHaveBeenCalledTimes(1)
    expect(() => bootstrapRenderer(null)).toThrow('#root missing from index.html')
  })

  it('auto-bootstraps on import when document has #root and skips when #root is absent', async () => {
    vi.resetModules()
    const missingRootDoc = { getElementById: vi.fn(() => null) }
    vi.stubGlobal('document', missingRootDoc)
    vi.stubGlobal('window', {})
    await import('./main')
    expect(createRootMock).not.toHaveBeenCalled()

    vi.resetModules()
    const rootEl = fakeElement()
    const invoke = vi.fn().mockResolvedValue(1)
    const tauriWindow: { agentyard?: AgentyardApi; __TAURI_INTERNALS__: { invoke: typeof invoke } } = {
      __TAURI_INTERNALS__: { invoke }
    }
    const presentRootDoc = { getElementById: vi.fn((id: string) => (id === 'root' ? rootEl : null)) }
    vi.stubGlobal('document', presentRootDoc)
    vi.stubGlobal('window', tauriWindow)

    await import('./main')
    expect(tauriWindow.agentyard).toBeDefined()
    expect(createRootMock).toHaveBeenCalledExactlyOnceWith(rootEl)
  })
})
