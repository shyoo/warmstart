import type { JSX } from 'react'
import type { ThemePreference } from '@shared/ipc'

export const THEME_OPTIONS: ReadonlyArray<{
  value: ThemePreference
  label: string
  title: string
}> = [
  {
    value: 'light',
    label: 'Light',
    title: 'Light theme (dark sidebar, light workspace)'
  },
  {
    value: 'dark',
    label: 'Dark',
    title: 'Dark theme'
  },
  {
    value: 'system',
    label: 'System',
    title: 'System theme (follow OS appearance)'
  }
]

const THEME_ICONS: Record<ThemePreference, JSX.Element> = {
  light: (
    <>
      <circle cx="8" cy="8" r="3" />
      <path d="M8 1.5v1.5M8 13v1.5M1.5 8H3M13 8h1.5M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M12.6 3.4l-1.1 1.1M4.5 11.5l-1.1 1.1" />
    </>
  ),
  dark: <path d="M13.2 9.8A5.5 5.5 0 1 1 6.2 2.8a4.3 4.3 0 0 0 7 7Z" />,
  system: (
    <>
      <rect x="2" y="2.5" width="12" height="8.5" rx="1.2" />
      <path d="M5.5 13.5h5M8 11v2.5" />
    </>
  )
}

export function SidebarThemeIcon({ theme }: { theme: ThemePreference }): JSX.Element {
  return (
    <svg
      className="sidebar-theme-icon"
      viewBox="0 0 16 16"
      width={12}
      height={12}
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {THEME_ICONS[theme]}
    </svg>
  )
}

export function SidebarThemeSwitcher({
  theme,
  disabled,
  onSelect
}: {
  theme: ThemePreference
  disabled?: boolean
  onSelect: (theme: ThemePreference) => void
}): JSX.Element {
  return (
    <div className="sidebar-theme">
      <div className="sidebar-theme-group" role="group" aria-label="Theme">
        {THEME_OPTIONS.map((opt) => {
          const active = opt.value === theme
          return (
            <button
              key={opt.value}
              type="button"
              className={`sidebar-theme-btn${active ? ' sidebar-theme-btn--active' : ''}`}
              data-theme-option={opt.value}
              aria-label={`${opt.label} theme`}
              aria-pressed={active}
              title={opt.title}
              disabled={disabled}
              onClick={() => {
                if (opt.value !== theme) onSelect(opt.value)
              }}
            >
              <SidebarThemeIcon theme={opt.value} />
              <span className="sidebar-theme-label">{opt.label}</span>
            </button>
          )
        })}
      </div>
    </div>
  )
}
