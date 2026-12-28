import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { ModelOptions, Worker } from '@shared/protocol'
import { ModelTable } from './ModelTable'

const agyOptions: ModelOptions = {
  adapterId: 'antigravity-cli',
  costModelId: 'google',
  selectableEffort: true,
  models: [
    { id: 'gemini-4-helium', label: 'Gemini Helium', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'gemini' },
    { id: 'claude-opus-5-5', label: 'Opus 5.5', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'claude' }
  ],
  pools: [
    { id: 'gemini', label: 'Gemini', models: ['gemini-4-helium'] },
    { id: 'claude', label: 'Claude/GPT', models: ['claude-opus-5-5'] }
  ]
}

const baseWorker = (over: Partial<Worker> = {}): Worker => ({
  id: 'w-agy',
  adapterId: 'antigravity-cli',
  label: 'Antigravity',
  isolationRoot: '/tmp/agy',
  enabled: true,
  humanOccupied: false,
  maxConcurrent: 1,
  defaultModel: 'gemini-4-helium',
  defaultEffort: 'high',
  defaultModels: { gemini: 'gemini-4-helium', claude: 'claude-opus-5-5' },
  defaultEfforts: null,
  role: 'both',
  identity: null,
  health: null,
  credits: null,
  creditsIntent: null,
  modelRoutes: null,
  unattendedAuthority: 'full-user',
  createdAt: 0,
  retiredAt: null,
  sortOrder: 0,
  ...over
})

describe('ModelTable multi-pool effort independence (t1732)', () => {
  it('does not leak scalar defaultEffort from Gemini onto Opus', () => {
    const html = renderToStaticMarkup(
      <ModelTable worker={baseWorker({ defaultModel: 'gemini-4-helium', defaultEffort: 'high', defaultEfforts: null })} options={agyOptions} busy={false} onPatch={() => {}} />
    )
    expect(html).toContain('Gemini Helium · High')
    expect(html).toContain('Opus 5.5 · Med')
  })

  it('renders independent stored defaultEfforts for each quota pool', () => {
    const html = renderToStaticMarkup(
      <ModelTable
        worker={baseWorker({
          defaultModel: 'gemini-4-helium',
          defaultEffort: 'high',
          defaultEfforts: { gemini: 'high', claude: 'medium' }
        })}
        options={agyOptions}
        busy={false}
        onPatch={() => {}}
      />
    )
    expect(html).toContain('Gemini Helium · High')
    expect(html).toContain('Opus 5.5 · Med')
  })
})

describe('ModelTable shared Judgment & summary picker (t1734)', () => {
  it('renders the dedicated Judgment & summary model picker with stored model/effort', () => {
    const html = renderToStaticMarkup(
      <ModelTable
        worker={baseWorker({
          judgmentModel: 'gemini-4-helium',
          judgmentEffort: 'low',
          summarisingModel: 'gemini-4-helium',
          summarisingEffort: 'low'
        })}
        options={agyOptions}
        busy={false}
        onPatch={() => {}}
      />
    )
    expect(html).toContain('Judgment &amp; summary')
    expect(html).toContain('Gemini Helium · Low')
    expect(html).not.toContain('Currently split:')
  })

  it('notes when legacy judgmentModel and summarisingModel differ', () => {
    const html = renderToStaticMarkup(
      <ModelTable
        worker={baseWorker({
          judgmentModel: 'claude-opus-5-5',
          judgmentEffort: 'low',
          summarisingModel: 'gemini-4-helium',
          summarisingEffort: 'low'
        })}
        options={agyOptions}
        busy={false}
        onPatch={() => {}}
      />
    )
    expect(html).toContain('Currently split:')
    expect(html).toContain('Selecting a model above sets both.')
  })
})
