import { useEffect, useState } from 'react'
import type { RpcResult } from '@shared/protocol'
import type { Task } from '@shared/tasks'
import { DEBATE_VERDICT_LABELS } from '@shared/tasks'
import { rpc, useDaemonEvents } from '../../lib/daemon'
import { Markdown } from './Markdown'

/**
 * Pure presentation half of `DebateBoard`, exported separately so SSR tests can verify every
 * round, confidence cell, citation warning, and XSS guard deterministically.
 */
export function DebateBoardView({
  task,
  board
}: {
  task: Task
  board: RpcResult<'task.debateState'>
}): React.JSX.Element | null {
  if (!task.debate || !board) return null
  const { debate, seats, organizer } = board
  const rounds = Math.max(1, ...seats.map((s) => s.rounds.length))

  return (
    <section className="debate-board" aria-label="The debate">
      <header className="debate-board-head">
        <span className="debate-board-title">
          {seats.length} seat{seats.length === 1 ? '' : 's'} · round {debate.round} of at most{' '}
          {debate.rounds} · {debate.exchange === 'full' ? 'verbatim exchange' : 'organizer’s digest'}
        </span>
        {debate.verdict && (
          <span className="debate-board-verdict">Verdict: {DEBATE_VERDICT_LABELS[debate.verdict]}</span>
        )}
      </header>

      {seats.length === 0 ? (
        <p className="dim">The seats have not been filed yet.</p>
      ) : (
        Array.from({ length: rounds }, (_, r) => (
          <div key={`round-${r}`} className="debate-round">
            <h4 className="debate-round-label">Round {r + 1}</h4>
            <div className="debate-round-seats">
              {seats.map((seat, i) => {
                const position = seat.rounds[r]
                // ⛔ Unresolved only. A list of every path that *did* resolve is a wall of text
                // saying nothing happened, which is how a report stops being read.
                const missing = (position?.citations ?? []).filter((c) => !c.exists)
                return (
                  <article key={seat.taskId} className="debate-seat">
                    <header className="debate-seat-head">
                      <span className="debate-seat-name">
                        Seat {i + 1} · t{seat.seq}
                      </span>
                      <span className="debate-seat-who">
                        {[seat.model, seat.adapterId].filter(Boolean).join(' · ') || seat.status}
                      </span>
                    </header>
                    {missing.length > 0 && (
                      <p className="debate-seat-citations">
                        ⚠️ Cites {missing.length} {missing.length === 1 ? 'path that does' : 'paths that do'} not
                        resolve in this repository: {missing.map((c) => c.path).join(', ')}.
                      </p>
                    )}
                    {position ? (
                      <div className="debate-seat-text">
                        <table className="debate-position-meta" aria-label={`Seat ${i + 1} response details`}>
                          <tbody>
                            <tr>
                              <th scope="row">Confidence</th>
                              <td>{position.confidence ?? 'Not stated'}</td>
                            </tr>
                          </tbody>
                        </table>
                        <Markdown text={position.text} />
                      </div>
                    ) : (
                      <p className="dim">
                        {seat.status === 'completed' ? 'No position recorded.' : `Still ${seat.status}.`}
                      </p>
                    )}
                  </article>
                )
              })}
            </div>
            {/* The organizer's own turn for this round, which is the brief that opened the next one
                or — on the last row — the agreement. */}
            {organizer[r] && (
              <div className="debate-organizer">
                <span className="debate-organizer-label">Organizer</span>
                <Markdown text={organizer[r].text} />
              </div>
            )}
          </div>
        ))
      )}
    </section>
  )
}

/**
 * The debate board: one column per seat, one row per round, the organizer's words between them.
 *
 * Stays mounted even after a `discuss` verdict transitions `task.kind` from `'debate'` to
 * `'conversation'`, because `task.debate` preserves the roster, rounds, and verdict.
 */
export function DebateBoard({ task }: { task: Task }): React.JSX.Element | null {
  const [board, setBoard] = useState<RpcResult<'task.debateState'>>(null)
  const [refreshRev, setRefreshRev] = useState(0)

  useDaemonEvents((event) => {
    if (
      event.type === 'task.changed' &&
      (event.task.id === task.id || event.task.parentTaskId === task.id)
    ) {
      setRefreshRev((rev) => rev + 1)
    }
  })

  useEffect(() => {
    if (!task.debate) {
      setBoard(null)
      return
    }
    let live = true
    void rpc('task.debateState', { id: task.id })
      .then((next) => {
        if (live) setBoard(next)
      })
      .catch(() => {
        if (live) setBoard(null)
      })
    return () => {
      live = false
    }
  }, [task.id, task.debate, task.updatedAt, refreshRev])

  return <DebateBoardView task={task} board={board} />
}
