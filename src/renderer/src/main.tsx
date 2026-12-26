import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import '@fontsource-variable/google-sans-flex/opsz.css'
import '@fontsource-variable/google-sans-code'
import '@fontsource-variable/google-sans-code/wght-italic.css'
import { Root } from './Root'
import { ConfirmationHost } from './components/ConfirmationHost'
import { installTauriAgentyardBridge } from './lib/tauri-bridge'
import './styles/app.css'

/**
 * Install the Tauri `window.agentyard` bridge when running under Tauri (no-op in Electron/web)
 * and mount the React root.
 */
export function bootstrapRenderer(
  root: HTMLElement | null =
    typeof document === 'undefined' ? null : document.getElementById('root')
): void {
  if (!root) throw new Error('#root missing from index.html')

  installTauriAgentyardBridge()

  createRoot(root).render(
    <StrictMode>
      <Root />
      <ConfirmationHost />
    </StrictMode>
  )
}

if (typeof document !== 'undefined' && document.getElementById('root')) {
  bootstrapRenderer()
}
