import { useEffect, useRef } from 'react'
import { Terminal as Xterm } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import '@xterm/xterm/css/xterm.css'
import { rpc, useDaemonEvents } from '../lib/daemon'
import { acquireTauriSessionStreamInterest } from '../lib/tauri-bridge'
import { useUiSettings } from '../lib/uisettings'

/**
 * The real agent TUI, not a reconstruction.
 *
 * ⛔ These bytes are for the human. Nothing reads them to decide anything - session state, usage and
 * context all come from the transcript. See AGENTS.md.
 *
 * `interactive` is the "take the keyboard" switch: read-only by default, because a stray keystroke
 * into a running agent is a real edit to somebody's repository.
 */
export function TerminalPane({
  sessionId,
  interactive
}: {
  sessionId: string
  interactive: boolean
}): React.JSX.Element {
  const hostRef = useRef<HTMLDivElement | null>(null)
  const termRef = useRef<Xterm | null>(null)
  const fitRef = useRef<FitAddon | null>(null)
  const interactiveRef = useRef(interactive)
  const { settings: uiSettings } = useUiSettings()
  useEffect(() => {
    interactiveRef.current = interactive
  })

  useEffect(() => acquireTauriSessionStreamInterest(), [])

  useEffect(() => {
    const host = hostRef.current
    if (!host) return

    const style = getComputedStyle(document.body)
    const term = new Xterm({
      fontFamily: style.getPropertyValue('--font-mono').trim() || 'monospace',
      fontSize: 12,
      lineHeight: 1.2,
      cursorBlink: interactiveRef.current,
      convertEol: false,
      scrollback: 5000,
      theme: {
        background: style.getPropertyValue('--color-bg').trim() || '#0e1013',
        foreground: style.getPropertyValue('--color-text').trim() || '#e6e8ec'
      }
    })
    const fit = new FitAddon()
    term.loadAddon(fit)
    term.open(host)
    fit.fit()
    termRef.current = term
    fitRef.current = fit

    // Replay what the daemon buffered, so reopening the window does not look like lost history.
    void rpc('session.backscroll', { id: sessionId }).then(({ data }) => {
      if (data) term.write(data)
    })

    term.onData((data) => {
      if (interactiveRef.current) void rpc('session.write', { id: sessionId, data })
    })

    const resize = () => {
      try {
        fit.fit()
        void rpc('session.resize', { id: sessionId, cols: term.cols, rows: term.rows })
      } catch {
        // The pane can be measured mid-layout; the next resize corrects it.
      }
    }
    let disposed = false
    const observer = new ResizeObserver(resize)
    observer.observe(host)
    resize()
    void document.fonts?.ready.then(() => {
      if (disposed) return
      term.clearTextureAtlas()
      resize()
    })

    return () => {
      disposed = true
      observer.disconnect()
      term.dispose()
      termRef.current = null
      fitRef.current = null
    }
  }, [sessionId])

  useEffect(() => {
    const syncTheme = () => {
      const term = termRef.current
      if (!term) return
      const style = getComputedStyle(document.body)
      term.options.theme = {
        background: style.getPropertyValue('--color-bg').trim() || '#0e1013',
        foreground: style.getPropertyValue('--color-text').trim() || '#e6e8ec'
      }
    }
    syncTheme()
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return
    const media = window.matchMedia('(prefers-color-scheme: light)')
    const onChange = () => syncTheme()
    media.addEventListener?.('change', onChange)
    return () => {
      media.removeEventListener?.('change', onChange)
    }
  }, [uiSettings.theme, sessionId])

  useDaemonEvents((event) => {
    if (event.type === 'session.data' && event.sessionId === sessionId) {
      termRef.current?.write(event.data)
    }
    if (event.type === 'session.exit' && event.sessionId === sessionId) {
      termRef.current?.write(`\r\n\x1b[2m-- session exited (${event.exitCode ?? '?'}) --\x1b[0m\r\n`)
    }
  })

  return <div className="term" ref={hostRef} />
}
