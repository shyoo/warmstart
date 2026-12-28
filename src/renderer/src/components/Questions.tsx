import { useCallback, useEffect, useRef, useState } from 'react'
import type { DirectoryQuestionDetails, Question } from '@shared/tasks'
import { rpc, useDaemonEvents } from '../lib/daemon'
import { isSubmitKey, useUiSettings } from '../lib/uisettings'
import { ImageChips, usePastedImages } from '../lib/pasteimages'
import { Markdown } from './thread/Markdown'
import { useIsRemote } from '../lib/target'
import { LatestResponse } from '../lib/latestresponse'
import { Pill, PillOptions, type PillOption } from './Pill'

/** The same answer-time attachments the task composer offers — a question is where a person most
 * needs to hand over a directory, because that is where an agent's NEEDS DECISION lands. */
const ANSWER_ATTACH_OPTIONS: PillOption[] = [
  { value: 'file', label: 'Add file or image' },
  { value: 'folder', label: 'Add folder' }
]

/**
 * Answering a question an agent asked.
 *
 * ⛔ **Not an approval, and it must not look like one.** An approval is a verdict from a closed set,
 * which is why it is three buttons in a strip. A question's answer set was written by whoever asked,
 * its options carry the asker's own prose about what each one costs, and the useful answer is very
 * often *a choice plus a caveat*. So there is always a text box, on every kind — an interface that
 * made you pick one of three and say nothing else would throw away the sentence that mattered.
 *
 * ⚠️ A **parked** question renders identically. The session that asked has gone, so answering it
 * cannot return into a tool result any more — it goes into the thread, and the next run reads it.
 * From the operator's side that difference is not their problem, so it is one line of explanation
 * and not a different control.
 */
/** Structured directory request details, with a fallback parse for legacy cards lacking `directory`. */
export function directoryDetailsOf(question: Question): DirectoryQuestionDetails | null {
  if (question.origin !== 'request_directory') return null
  if (question.directory?.path) return question.directory
  const pathMatch = /`([^`]+)`/.exec(question.question)
  if (!pathMatch?.[1]) return null
  const reasonMatch = /Why it says it needs it:\s*([\s\S]+)$/.exec(question.question)
  return {
    path: pathMatch[1],
    reason: reasonMatch?.[1]?.trim() || 'the work needs it',
    ...(question.question.includes('create and access') ? { create: true } : {})
  }
}

export function QuestionCard({
  question,
  onAnswered,
  compact = false
}: {
  question: Question
  onAnswered?: () => void
  /** The strip above the work, where there is room for the options and nothing else. */
  compact?: boolean
}): React.JSX.Element {
  const { settings } = useUiSettings()
  /**
   * ⛔ One state object, updated only through functional updaters. `isMulti` and `chosen` used to
   * be separate `useState`s, with `toggle` reading `isMulti` straight from the render closure. A
   * real click on "+ select multiple" immediately followed by clicks on two options can land in
   * the same React batch (no repaint between them, e.g. React 18+ automatic batching across
   * same-tick event dispatches) — every queued update then runs against the *pre-toggle* closure,
   * so the option clicks saw `isMulti` still `false` and only the last click's option survived, as
   * if it were still single-select. Keeping both fields in one object updated via `setSelection(prev
   * => ...)` makes every update read the true latest state in order, batched or not.
   */
  const [selection, setSelection] = useState<{ isMulti: boolean; chosen: string[] }>({
    isMulti: question.kind === 'multi',
    chosen: []
  })
  const { isMulti, chosen } = selection
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  /**
   * The **Other** row: an answer the asker did not think of.
   *
   * ⛔ Its own row among the options and not just the box underneath, which is what this used to
   * be. The box was there the whole time, but beneath a list of numbered choices it reads as a
   * footnote to whichever one you picked — so an operator whose real answer was *none of these*
   * either picked the closest option and hoped the caveat carried it, or answered nothing. Claude
   * Code's own `AskUserQuestion` offers *Other* as a choice for exactly this reason, and the set of
   * answers is genuinely open: the options are one agent's guess at what you might say.
   *
   * ⚠️ Selecting it clears the chosen options rather than adding to them. "Other, and also option
   * two" is not what the word means, and `renderAnswer` would hand the agent both.
   */
  const [other, setOther] = useState(false)
  const [rejecting, setRejecting] = useState(false)
  const [rejectText, setRejectText] = useState('')
  const textRef = useRef<HTMLTextAreaElement>(null)
  const rejectRef = useRef<HTMLTextAreaElement>(null)
  // ⛔ The same attachments the composer offers, because the question card is where an agent's
  // NEEDS DECISION lands — and answering "attach C:\Dev\site" with nowhere to attach it is the
  // t521 dead end. A folder answered with is granted to the task exactly as a composed one is.
  const paste = usePastedImages()
  const attachmentPickerRef = useRef<HTMLInputElement>(null)
  const remoteFleet = useIsRemote()

  useEffect(() => {
    setSelection((prev) => ({ ...prev, isMulti: question.kind === 'multi' }))
  }, [question.kind])

  const hasOptions = question.options.length > 0

  const toggle = (id: string): void => {
    setOther(false)
    setSelection((prev) => ({
      ...prev,
      chosen: prev.isMulti
        ? prev.chosen.includes(id)
          ? prev.chosen.filter((x) => x !== id)
          : [...prev.chosen, id]
        : [id]
    }))
  }

  const toggleMulti = (): void => {
    setSelection((prev) => {
      const next = !prev.isMulti
      return { isMulti: next, chosen: next ? prev.chosen : prev.chosen.slice(0, 1) }
    })
  }

  const chooseOther = (): void => {
    setOther((prev) => {
      if (prev) return false
      setSelection((sel) => ({ ...sel, chosen: [] }))
      // ⚠️ After the state settles, so the box it focuses is the one this click just made relevant.
      setTimeout(() => textRef.current?.focus(), 0)
      return true
    })
  }

  const answer = async (optionIds = other ? [] : chosen, overrideText?: string): Promise<void> => {
    const bodyText = (overrideText !== undefined ? overrideText : text).trim()
    setBusy(true)
    try {
      await rpc('question.answer', {
        id: question.id,
        optionIds,
        ...(bodyText ? { text: bodyText } : {}),
        ...(paste.ids.length > 0 ? { attachmentIds: paste.ids } : {})
      })
      onAnswered?.()
    } finally {
      setBusy(false)
    }
  }

  const trustAndAllow = async (): Promise<void> => {
    setBusy(true)
    try {
      await rpc('settings.set', { directoryAccessMode: 'trust' })
      await rpc('question.answer', { id: question.id, optionIds: ['grant'] })
      onAnswered?.()
    } finally {
      setBusy(false)
    }
  }

  // ⛔ Nothing chosen, nothing typed and nothing attached is not an answer. The agent is waiting on
  // content, and an empty submission would reach it as "the operator gave no answer" — which is
  // what parking already says, more honestly, without anyone having pressed a button. An attached
  // folder on its own *is* content: granting a directory the agent asked for needs no prose.
  const empty = (other || chosen.length === 0) && !text.trim() && paste.ids.length === 0

  if (compact) {
    return (
      <span className="attention-answers">
        {question.options.slice(0, 3).map((option) => (
          <button
            key={option.id}
            className="btn"
            disabled={busy}
            title={option.detail ?? option.label}
            onClick={() => void answer([option.id])}
          >
            {option.label}
          </button>
        ))}
      </span>
    )
  }

  const dirDetails = !compact ? directoryDetailsOf(question) : null
  if (dirDetails) {
    return (
      <div className={`question-card question-card--dir${question.parkedAt ? ' question-card--parked' : ''}`}>
        <div className="question-head">
          <span className="tag tag--human">{question.header ?? 'Directory access'}</span>
          {dirDetails.create && <span className="tag">will create</span>}
          {question.parkedAt && (
            <span className="dim question-parked">
              The previous session ended. Allowing will resume execution on a new run.
            </span>
          )}
        </div>
        <div className="dir-request-body">
          <code className="dir-request-path">{dirDetails.path}</code>
          <p className="dir-request-reason">{dirDetails.reason}</p>
          <p className="dim question-hint">
            Allowing attaches this folder to the task (and its subtasks) and restarts the run with it writable (costs tokens).
          </p>
        </div>
        {!rejecting ? (
          <div className="dir-request-actions">
            <button
              type="button"
              className="btn btn--primary"
              disabled={busy}
              onClick={() => void answer(['grant'], '')}
            >
              {busy ? 'Allowing…' : 'Yes, allow'}
            </button>
            <button
              type="button"
              className="btn btn--danger"
              disabled={busy}
              onClick={() => {
                setRejecting(true)
                setTimeout(() => rejectRef.current?.focus(), 0)
              }}
            >
              No, reject…
            </button>
            {!remoteFleet && (
              <button
                type="button"
                className="btn btn--ghost"
                disabled={busy}
                title="Switch Settings → Fleet settings → Directory access requests to Trust mode and allow this folder"
                onClick={() => void trustAndAllow()}
              >
                Always trust
              </button>
            )}
          </div>
        ) : (
          <>
            <textarea
              ref={rejectRef}
              className="ask-input question-input"
              rows={2}
              value={rejectText}
              placeholder="Reason for rejecting (optional — tells the agent why)..."
              onChange={(e) => setRejectText(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Escape') {
                  e.preventDefault()
                  setRejecting(false)
                } else if (isSubmitKey(e, settings.enterBehavior) && !busy) {
                  e.preventDefault()
                  void answer(['refuse'], rejectText)
                }
              }}
            />
            <div className="dir-request-actions">
              <button
                type="button"
                className="btn btn--danger"
                disabled={busy}
                onClick={() => void answer(['refuse'], rejectText)}
              >
                {busy ? 'Rejecting…' : 'Confirm reject'}
              </button>
              <button
                type="button"
                className="btn btn--ghost"
                disabled={busy}
                onClick={() => setRejecting(false)}
              >
                Cancel
              </button>
            </div>
          </>
        )}
      </div>
    )
  }

  return (
    <div className={`question-card${question.parkedAt ? ' question-card--parked' : ''}`}>
      <div className="question-head">
        <span className="tag tag--human">{question.header ?? 'Decision needed'}</span>
        {hasOptions && (
          <button
            type="button"
            className="question-mode-toggle"
            onClick={toggleMulti}
            title={isMulti ? 'Switch to single-choice' : 'Switch to multiple-checkboxes'}
          >
            {isMulti ? '✓ multiple choices' : '+ select multiple'}
          </button>
        )}
        {question.parkedAt && (
          <span className="dim question-parked">
            The previous session ended. Answering will resume execution on a new run.
          </span>
        )}
      </div>
      {question.origin === 'task_split' ? (
        <ApprovalBody text={question.question} />
      ) : (
        <p className="question-text">{question.question}</p>
      )}

      {hasOptions && (
        <div className="question-options">
          {question.options.map((option) => (
            <button
              key={option.id}
              type="button"
              className={`question-option${chosen.includes(option.id) ? ' question-option--on' : ''}`}
              disabled={busy}
              onClick={() => toggle(option.id)}
            >
              <span className={`question-mark${isMulti ? ' question-mark--multi' : ''}`}>
                {chosen.includes(option.id) ? '✓' : ''}
              </span>
              <span className="question-option-body">
                <span className="question-option-label">{option.label}</span>
                {/* ⛔ Shown, never truncated into a tooltip. This is the asker's account of what
                    choosing it means, and it is the part that makes the choice answerable. */}
                {option.detail && <span className="question-option-detail">{option.detail}</span>}
              </span>
            </button>
          ))}
          {/* The row for an answer that is not on the list. Same shape as the options, because it
              is one of them — the difference is that you write it. */}
          <button
            type="button"
            className={`question-option question-option--other${other ? ' question-option--on' : ''}`}
            disabled={busy}
            onClick={chooseOther}
          >
            <span className={`question-mark${isMulti ? ' question-mark--multi' : ''}`}>
              {other ? '✓' : ''}
            </span>
            <span className="question-option-body">
              <span className="question-option-label">Other — custom response</span>
              <span className="question-option-detail">
                Specify a custom response below without selecting a predefined option.
              </span>
            </span>
          </button>
          {isMulti && !other && <p className="question-hint dim">Choose all that apply.</p>}
        </div>
      )}

      <textarea
        ref={textRef}
        className="ask-input question-input"
        rows={hasOptions && !other ? 2 : 3}
        value={text}
        placeholder={
          !hasOptions || other
            ? 'Type your response here...'
            : 'Optional comment or instructions for the agent...'
        }
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (isSubmitKey(e, settings.enterBehavior) && !busy && !empty && !paste.busy) {
            e.preventDefault()
            void answer()
          }
        }}
      />

      <ImageChips paste={paste} />
      <div className="question-actions">
        <input
          ref={attachmentPickerRef}
          type="file"
          multiple
          hidden
          onChange={(e) => {
            const files = [...(e.currentTarget.files ?? [])]
            e.currentTarget.value = ''
            void paste.addFiles(files)
          }}
        />
        <Pill
          className="composer-attachment"
          ariaLabel="Add attachment"
          title="Attach file, image, or folder — a folder answered with is granted to this task"
          label="+"
          menu={(close) => (
            <PillOptions
              // ⚠️ A folder is attached by *path*, and the OS picker only knows this computer's
              // disk; on a remote fleet that path would name nothing. Files upload their bytes.
              options={remoteFleet ? ANSWER_ATTACH_OPTIONS.filter((o) => o.value !== 'folder') : ANSWER_ATTACH_OPTIONS}
              value=""
              ariaLabel="Add attachment"
              onPick={(next) => {
                close()
                if (next === 'file') attachmentPickerRef.current?.click()
                else if (next === 'folder') void paste.addFolders()
              }}
            />
          )}
        />
        <button
          className="btn btn--primary"
          disabled={busy || empty || paste.busy}
          onClick={() => void answer()}
        >
          {busy ? 'Answering…' : 'Answer'}
        </button>
        <span className="dim question-hint">
          {other && !text.trim()
            ? 'Enter your response in the text field above.'
            : question.parkedAt
              ? 'Saved to thread and included in the next agent turn.'
              : 'Agent is waiting for your response.'}
        </span>
      </div>
    </div>
  )
}

/**
 * A split-approval question body: the daemon's framing plus, for a delegation card carrying full
 * piece instructions, the instructions behind an expander (`splitApprovalFor`).
 *
 * ⛔ **Collapsed past twelve lines, open by press — never by itself.** The head is the eight
 * framing lines the daemon writes (what is being approved and what each press does), so the
 * card still reads as a decision at a glance; the instruction sits behind the press, in the
 * card either way (`hidden`, never fetched on open — an expander that loaded on demand would
 * be a second place the bytes could fail to arrive). Rendered with the thread's closed
 * markdown subset: the instruction is agent output, and agent output is text, never markup
 * (`thread/Markdown`). Other origins keep the plain `<p>`: their bodies are conversational,
 * and collapsing the question being answered would hide the thing the box below answers.
 */
const APPROVAL_HEAD_LINES = 8
const APPROVAL_COLLAPSE_AFTER_LINES = 12

export function ApprovalBody({ text }: { text: string }): React.JSX.Element {
  const [open, setOpen] = useState(false)
  const lines = text.split('\n')
  if (lines.length <= APPROVAL_COLLAPSE_AFTER_LINES) {
    return (
      <div className="question-text">
        <Markdown text={text} />
      </div>
    )
  }
  const head = lines.slice(0, APPROVAL_HEAD_LINES).join('\n')
  const rest = lines.slice(APPROVAL_HEAD_LINES).join('\n')
  const restLines = lines.length - APPROVAL_HEAD_LINES
  return (
    <div className="question-text">
      <Markdown text={head} />
      <button
        type="button"
        className="approval-toggle"
        aria-expanded={open}
        onClick={() => setOpen((prev) => !prev)}
      >
        {open ? 'Hide full instruction' : `Show full instruction (${restLines} more lines)`}
      </button>
      <div hidden={!open}>
        <Markdown text={rest} />
      </div>
    </div>
  )
}

/**
 * Every open question on one task, in its thread.
 *
 * ⛔ The thread and not the ledger. A question is something to answer, and everything else that a
 * person answers about a task lives beside the composer — putting it in the read-only column on the
 * right would make it look like a fact rather than a prompt.
 */
export function TaskQuestions({
  taskId,
  taskStatus
}: {
  taskId: string
  taskStatus?: string
}): React.JSX.Element | null {
  const [open, setOpen] = useState<Question[]>([])
  const responses = useRef(new LatestResponse())

  const refresh = useCallback(() => {
    void responses.current.apply(
      rpc('question.forTask', { taskId }),
      (all) => setOpen(all.filter((q) => q.answeredAt === null)),
      () => setOpen([])
    )
  }, [taskId])

  useEffect(refresh, [refresh])
  useDaemonEvents((event) => {
    if (
      event.type === 'question.opened' ||
      event.type === 'question.answered' ||
      event.type === 'question.parked'
    ) {
      if (event.question.taskId === taskId) refresh()
    }
  })

  if (taskStatus === 'completed' || taskStatus === 'cancelled') return null
  if (open.length === 0) return null
  return (
    <div className="question-list">
      {open.map((question) => (
        <QuestionCard key={question.id} question={question} onAnswered={refresh} />
      ))}
    </div>
  )
}
