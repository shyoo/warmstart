import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Question } from '@shared/tasks'

const remoteState = { value: false }

vi.mock('../lib/target', () => ({
  useIsRemote: () => remoteState.value
}))

vi.mock('../lib/uisettings', () => ({
  isSubmitKey: () => false,
  useUiSettings: () => ({ settings: { enterBehavior: 'enter' } })
}))

vi.mock('../lib/pasteimages', () => ({
  ImageChips: () => null,
  usePastedImages: () => ({ ids: [], busy: false, addFiles: async () => {}, addFolders: async () => {} })
}))

import { QuestionCard, directoryDetailsOf } from './Questions'

function dirQuestion(overrides: Partial<Question> = {}): Question {
  return {
    id: 'q-dir-1',
    sessionId: 's-1',
    runId: 'r-1',
    taskId: 't-1',
    projectId: 'p-1',
    origin: 'request_directory',
    kind: 'choice',
    header: 'Directory access',
    question:
      'The agent is asking to read and write `C:\\Dev\\inkland`, which is outside its workspace.\n\n' +
      'Why it says it needs it: Read original Avatar and Sprout artwork',
    options: [
      { id: 'grant', label: 'Yes, allow access', detail: 'Attaches and restarts — costs tokens.' },
      { id: 'refuse', label: 'No, deny', detail: 'Tells the agent no.' }
    ],
    directory: {
      path: 'C:\\Dev\\inkland',
      reason: 'Read original Avatar and Sprout artwork'
    },
    askedAt: Date.now(),
    deadlineAt: null,
    answeredAt: null,
    answer: null,
    answeredBy: null,
    parkedAt: Date.now(),
    ...overrides
  }
}

describe('QuestionCard for directory access (t1606)', () => {
  it('renders a streamlined Yes / No / Always trust card locally without generic question chrome', () => {
    remoteState.value = false
    const html = renderToStaticMarkup(<QuestionCard question={dirQuestion()} />)

    expect(html).toContain('Directory access')
    expect(html).toContain('C:\\Dev\\inkland')
    expect(html).toContain('Read original Avatar and Sprout artwork')
    expect(html).toContain('Yes, allow')
    expect(html).toContain('No, reject…')
    expect(html).toContain('Always trust')
    expect(html).toContain('costs tokens')
    expect(html).not.toContain('select multiple')
    expect(html).not.toContain('Other — custom response')
    expect(html).not.toContain('Add attachment')
  })

  it('hides Always trust on remote fleets and shows will create badge when creating a missing folder', () => {
    remoteState.value = true
    const html = renderToStaticMarkup(
      <QuestionCard
        question={dirQuestion({
          directory: {
            path: 'C:\\Dev\\new-assets',
            reason: 'Store generated assets',
            create: true
          }
        })}
      />
    )
    expect(html).toContain('will create')
    expect(html).toContain('Yes, allow')
    expect(html).toContain('No, reject…')
    expect(html).not.toContain('Always trust')
    remoteState.value = false
  })

  it('falls back to parsing legacy request_directory prose when structured directory is absent', () => {
    const details = directoryDetailsOf(dirQuestion({ directory: undefined }))
    expect(details).toEqual({
      path: 'C:\\Dev\\inkland',
      reason: 'Read original Avatar and Sprout artwork'
    })
  })

  it('keeps standard ask_human questions rendering options, Other, and Answer unchanged', () => {
    remoteState.value = false
    const standard: Question = {
      ...dirQuestion(),
      id: 'q-std-1',
      origin: 'ask_human',
      directory: undefined,
      header: 'Design choice',
      question: 'Which approach should we take?',
      options: [
        { id: 'a', label: 'Option A', detail: 'First path' },
        { id: 'b', label: 'Option B', detail: 'Second path' }
      ],
      parkedAt: null
    }
    const html = renderToStaticMarkup(<QuestionCard question={standard} />)
    expect(html).toContain('Option A')
    expect(html).toContain('Option B')
    expect(html).toContain('Other — custom response')
    expect(html).toContain('select multiple')
    expect(html).toContain('Answer')
    expect(html).not.toContain('Yes, allow')
    expect(html).not.toContain('Always trust')
  })
})
