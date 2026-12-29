import { describe, expect, it } from 'vitest'
import {
  bubbleSide,
  buildThreadItems,
  dedupeThreadMessages,
  isDuplicateRunAgentMessage,
  isPendingQueuedMessage,
  promptAnchors,
  runActivityAnchors,
  suppressedLandingMessageIds
} from './threadbubble'
import type { Run, TaskMessage } from '@shared/tasks'

describe('thread bubbles', () => {
  it('puts only human messages on the right', () => {
    expect(bubbleSide('human')).toBe('right')
    expect(bubbleSide('agent')).toBe('left')
    expect(bubbleSide('controller')).toBe('left')
    expect(bubbleSide('system')).toBe('left')
  })
  describe('promptAnchors', () => {
    const run = (id: string, startedAt: number): Run => ({ id, startedAt }) as Run

    it('hangs a run’s prompt under the request that caused it, not the answer', () => {
      const messages = [
        { id: 1, runId: null, role: 'human', ts: 100 },
        { id: 2, runId: 'r', role: 'system', ts: 110 },
        { id: 3, runId: 'r', role: 'agent', ts: 120 }
      ] as TaskMessage[]
      expect(promptAnchors(messages, [run('r', 105)])).toEqual(new Map([[1, 'r']]))
    })

    it('gives each run its own request, in order', () => {
      const messages = [
        { id: 1, runId: null, role: 'human', ts: 100 },
        { id: 2, runId: 'r1', role: 'agent', ts: 120 },
        { id: 3, runId: null, role: 'human', ts: 200 },
        { id: 4, runId: 'r2', role: 'agent', ts: 220 }
      ] as TaskMessage[]
      expect(promptAnchors(messages, [run('r2', 205), run('r1', 105)])).toEqual(
        new Map([
          [1, 'r1'],
          [3, 'r2']
        ])
      )
    })

    it('falls back to the run’s own answer when no unclaimed request precedes it', () => {
      const messages = [
        { id: 1, runId: null, role: 'human', ts: 100 },
        { id: 2, runId: 'r1', role: 'agent', ts: 120 },
        { id: 3, runId: 'r2', role: 'system', ts: 300 },
        { id: 4, runId: 'r2', role: 'agent', ts: 320 }
      ] as TaskMessage[]
      // r2 is a retry with nothing said in between, so it keeps the old anchor.
      expect(promptAnchors(messages, [run('r1', 105), run('r2', 290)])).toEqual(
        new Map([
          [1, 'r1'],
          [4, 'r2']
        ])
      )
    })

    it('anchors a task an agent filed on its opening message', () => {
      const messages = [
        { id: 1, runId: null, role: 'agent', ts: 100 },
        { id: 2, runId: 'r', role: 'agent', ts: 120 }
      ] as TaskMessage[]
      expect(promptAnchors(messages, [run('r', 105)])).toEqual(new Map([[1, 'r']]))
    })

    it('leaves a run unanchored when it has said nothing yet and claimed no request', () => {
      const messages = [
        { id: 1, runId: null, role: 'human', ts: 100 },
        { id: 2, runId: 'r1', role: 'agent', ts: 120 }
      ] as TaskMessage[]
      // The live run has no new note behind it and no message of its own: the tail draws its chip.
      expect(promptAnchors(messages, [run('r1', 105), run('r2', 200)])).toEqual(new Map([[1, 'r1']]))
    })
  })

  describe('buildThreadItems', () => {
    const promptMsg = { id: 1, role: 'human', text: 'Start task', ts: 100 } as TaskMessage
    const userMsg = { id: 2, role: 'human', text: 'Can you do X?', ts: 200 } as TaskMessage

    it('returns only messages when showLive is false', () => {
      const items = buildThreadItems([promptMsg], [{ text: 'thinking...', ts: 150 }], false)
      expect(items).toEqual([{ kind: 'message', message: promptMsg }])
    })

    it('returns messages and an empty live tail when activity is empty', () => {
      const items = buildThreadItems([promptMsg], [], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'activity', id: 'activity-live-tail', lines: [], isLiveTail: true }
      ])
    })

    it('keeps all activity in live tail when all lines arrived after the last message', () => {
      const lines = [
        { text: 'line 1', ts: 110 },
        { text: 'line 2', ts: 120 }
      ]
      const items = buildThreadItems([promptMsg], lines, true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'activity', id: 'activity-live-0', lines, isLiveTail: true }
      ])
    })

    it('breaks in-progress thinking bubble when user responds mid-flight', () => {
      const lines = [
        { text: 'agent saying something 1..', ts: 110 },
        { text: 'agent saying something 2..', ts: 120 },
        { text: 'agent saying something 3..', ts: 130 },
        { text: 'agent saying something 4..', ts: 210 }
      ]
      const items = buildThreadItems([promptMsg, userMsg], lines, true)

      expect(items).toHaveLength(4)
      expect(items[0]).toEqual({ kind: 'message', message: promptMsg })
      expect(items[1]).toEqual({
        kind: 'activity',
        id: 'activity-chunk-0',
        lines: [lines[0], lines[1], lines[2]],
        isLiveTail: false
      })
      expect(items[2]).toEqual({ kind: 'message', message: userMsg })
      expect(items[3]).toEqual({
        kind: 'activity',
        id: 'activity-live-1',
        lines: [lines[3]],
        isLiveTail: true
      })
    })

    it('emits an empty live tail if no lines have arrived yet after the user response', () => {
      const lines = [
        { text: 'agent saying something 1..', ts: 110 },
        { text: 'agent saying something 2..', ts: 120 }
      ]
      const items = buildThreadItems([promptMsg, userMsg], lines, true)

      expect(items).toHaveLength(4)
      expect(items[0]).toEqual({ kind: 'message', message: promptMsg })
      expect(items[1]).toEqual({
        kind: 'activity',
        id: 'activity-chunk-0',
        lines,
        isLiveTail: false
      })
      expect(items[2]).toEqual({ kind: 'message', message: userMsg })
      expect(items[3]).toEqual({
        kind: 'activity',
        id: 'activity-live-1',
        lines: [],
        isLiveTail: true
      })
    })

    it('puts a new narrative below the reply even if the clock moved backwards', () => {
      const before = { text: 'Checking the viewer', ts: 180, afterMessageId: promptMsg.id }
      const after = { text: 'The screenshot shows an error', ts: 190, afterMessageId: userMsg.id }
      const items = buildThreadItems([promptMsg, userMsg], [before, after], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'activity', id: 'activity-chunk-0', lines: [before], isLiveTail: false },
        { kind: 'message', message: userMsg },
        { kind: 'activity', id: 'activity-live-1', lines: [after], isLiveTail: true }
      ])
    })

    it('keeps a line sharing the reply millisecond in the live bubble', () => {
      const line = { text: 'Reply received', ts: userMsg.ts }
      const items = buildThreadItems([promptMsg, userMsg], [line], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: userMsg },
        { kind: 'activity', id: 'activity-live-0', lines: [line], isLiveTail: true }
      ])
    })

    it('keeps each of two mid-run replies between the activity that preceded and followed it', () => {
      const secondReply = { id: 3, role: 'human', text: 'One more detail', ts: 300 } as TaskMessage
      const lines = [
        { text: 'Before first reply', ts: 150, afterMessageId: 1 },
        { text: 'After first reply', ts: 250, afterMessageId: 2 },
        { text: 'After second reply', ts: 350, afterMessageId: 3 }
      ]
      expect(buildThreadItems([promptMsg, userMsg, secondReply], lines, true)).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'activity', id: 'activity-chunk-0', lines: [lines[0]], isLiveTail: false },
        { kind: 'message', message: userMsg },
        { kind: 'activity', id: 'activity-chunk-1', lines: [lines[1]], isLiveTail: false },
        { kind: 'message', message: secondReply },
        { kind: 'activity', id: 'activity-live-2', lines: [lines[2]], isLiveTail: true }
      ])
    })

    it('preserves preceding thinking steps on a mid-turn human reply after an agent message', () => {
      const openingAgent = { id: 1, role: 'agent', text: 'Delegated subtask', ts: 100 } as TaskMessage
      const midTurnHuman = { id: 2, role: 'human', text: 'Also check edge case', ts: 250 } as TaskMessage
      const lines = [
        { text: 'Reading module A', ts: 150, afterMessageId: 1 },
        { text: 'Running unit tests', ts: 180, afterMessageId: 1 }
      ]
      const items = buildThreadItems([openingAgent, midTurnHuman], lines, true, false, 120)
      expect(items).toEqual([
        { kind: 'message', message: openingAgent },
        { kind: 'activity', id: 'activity-chunk-0', lines, isLiveTail: false },
        { kind: 'message', message: midTurnHuman },
        { kind: 'activity', id: 'activity-live-1', lines: [], isLiveTail: true }
      ])
    })

    it('preserves preceding thinking steps on a mid-turn human reply after a system message', () => {
      const sysMsg = { id: 1, role: 'system', text: 'Rebased onto main', ts: 100 } as TaskMessage
      const midTurnHuman = { id: 2, role: 'human', text: 'Keep existing API', ts: 250 } as TaskMessage
      const lines = [
        { text: 'Inspecting rebase diff', ts: 150, afterMessageId: 1 }
      ]
      const items = buildThreadItems([sysMsg, midTurnHuman], lines, true, false, 120)
      expect(items).toEqual([
        { kind: 'message', message: sysMsg },
        { kind: 'activity', id: 'activity-chunk-0', lines, isLiveTail: false },
        { kind: 'message', message: midTurnHuman },
        { kind: 'activity', id: 'activity-live-1', lines: [], isLiveTail: true }
      ])
    })

    it('does not resurrect stale pre-run activity before a human reply that predates liveRunStartedAt', () => {
      const sysMsg = { id: 1, role: 'system', text: 'Question asked', ts: 100 } as TaskMessage
      const preRunHuman = { id: 2, role: 'human', text: 'Option A', ts: 200 } as TaskMessage
      const staleLines = [{ text: 'Old run narration', ts: 150, afterMessageId: 1 }]
      const newLine = { text: 'New run step', ts: 350, afterMessageId: 2 }
      const items = buildThreadItems([sysMsg, preRunHuman], [...staleLines, newLine], true, false, 300)
      expect(items).toEqual([
        { kind: 'message', message: sysMsg },
        { kind: 'message', message: preRunHuman },
        { kind: 'activity', id: 'activity-live-0', lines: [newLine], isLiveTail: true }
      ])
    })

    it('does not emit activity chunks before agent messages', () => {
      const agentMsg = { id: 2, role: 'agent', text: 'Here is the fix', ts: 200 } as TaskMessage
      const pastLine = { text: 'Running tests', ts: 150, afterMessageId: 1 }
      const newLine = { text: 'Next turn started', ts: 250, afterMessageId: 2 }
      const items = buildThreadItems([promptMsg, agentMsg], [pastLine, newLine], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: agentMsg },
        { kind: 'activity', id: 'activity-live-0', lines: [newLine], isLiveTail: true }
      ])
    })

    it('does not emit past interim activity before a question or human answer to it', () => {
      const questionMsg = {
        id: 2,
        role: 'system',
        text: 'The agent stopped to ask you something: Which option?',
        ts: 200
      } as TaskMessage
      const answerMsg = { id: 3, role: 'human', text: 'Option A', ts: 300 } as TaskMessage
      const pastNarration = [
        { text: '[Tool: read_file] src/index.ts', ts: 120, afterMessageId: 1 },
        { text: 'Analyzing implementation plan', ts: 150, afterMessageId: 1 }
      ]
      const items = buildThreadItems([promptMsg, questionMsg, answerMsg], pastNarration, true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: questionMsg },
        { kind: 'message', message: answerMsg },
        { kind: 'activity', id: 'activity-live-0', lines: [], isLiveTail: true }
      ])
    })

    it('places new words after a question answer into the live tail without resurrecting past narration', () => {
      const questionMsg = {
        id: 2,
        role: 'system',
        text: 'The agent stopped to ask you something: Which option?',
        ts: 200
      } as TaskMessage
      const answerMsg = { id: 3, role: 'human', text: 'Option A', ts: 300 } as TaskMessage
      const pastNarration = { text: 'Past interim steps', ts: 150, afterMessageId: 1 }
      const newStep = { text: 'Continuing with Option A', ts: 350, afterMessageId: 3 }
      const items = buildThreadItems([promptMsg, questionMsg, answerMsg], [pastNarration, newStep], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: questionMsg },
        { kind: 'message', message: answerMsg },
        { kind: 'activity', id: 'activity-live-0', lines: [newStep], isLiveTail: true }
      ])
    })

    it('keeps a still-queued follow-up below the active live bubble without splitting active turn activity', () => {
      const queuedMsg = {
        id: 2,
        role: 'human',
        text: 'Do this next',
        queued: true,
        deliveredAt: null,
        ts: 150
      } as TaskMessage
      const lines = [
        { text: 'Working before queue click', ts: 120, afterMessageId: 1 },
        { text: 'Still working in Turn 1 after queue click', ts: 180, afterMessageId: 1 }
      ]
      const items = buildThreadItems([promptMsg, queuedMsg], lines, true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'activity', id: 'activity-live-0', lines, isLiveTail: true },
        { kind: 'message', message: queuedMsg }
      ])
    })

    it('places still-queued follow-ups in FIFO order below completed replies even if given raw id order', () => {
      const queued1 = { id: 2, role: 'human', text: 'Queued first', queued: true, deliveredAt: null, ts: 150 } as TaskMessage
      const queued2 = { id: 3, role: 'human', text: 'Queued second', queued: true, deliveredAt: null, ts: 160 } as TaskMessage
      const answer1 = { id: 4, role: 'agent', text: 'Turn 1 answer', runId: 'r1', ts: 200 } as TaskMessage
      const items = buildThreadItems([promptMsg, queued1, queued2, answer1], [], false)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: answer1 },
        { kind: 'message', message: queued1 },
        { kind: 'message', message: queued2 }
      ])
    })

    it('keeps a delivered follow-up below Turn 1 answer with Turn 2 live activity below it', () => {
      const answer1 = { id: 3, role: 'agent', text: 'Turn 1 answer', runId: 'r1', ts: 200 } as TaskMessage
      const deliveredFollowup = {
        id: 2,
        role: 'human',
        text: 'Do this next',
        queued: false,
        deliveredAt: 250,
        ts: 150
      } as TaskMessage
      const turn2Line = { text: 'Starting Turn 2 work', ts: 260, afterMessageId: 3 }
      const items = buildThreadItems([promptMsg, answer1, deliveredFollowup], [turn2Line], true)
      expect(items).toEqual([
        { kind: 'message', message: promptMsg },
        { kind: 'message', message: answer1 },
        { kind: 'message', message: deliveredFollowup },
        { kind: 'activity', id: 'activity-live-0', lines: [turn2Line], isLiveTail: true }
      ])
    })
  })

  describe('isPendingQueuedMessage & promptAnchors for queued messages', () => {
    it('identifies only undelivered queued messages as pending', () => {
      expect(isPendingQueuedMessage({ queued: true, deliveredAt: null })).toBe(true)
      expect(isPendingQueuedMessage({ queued: true, deliveredAt: 123 })).toBe(false)
      expect(isPendingQueuedMessage({ queued: false, deliveredAt: null })).toBe(false)
      expect(isPendingQueuedMessage({ deliveredAt: null })).toBe(false)
    })

    it('never anchors a run onto a still-queued undelivered prompt, then anchors once delivered', () => {
      const messages = [
        { id: 1, runId: null, role: 'human', ts: 100, deliveredAt: 101 } as TaskMessage,
        { id: 3, runId: 'r1', role: 'agent', ts: 200, deliveredAt: null } as TaskMessage,
        { id: 2, runId: null, role: 'human', ts: 150, queued: true, deliveredAt: null } as TaskMessage
      ]
      const r1 = { id: 'r1', startedAt: 105 } as Run
      const r2 = { id: 'r2', startedAt: 250 } as Run
      expect(promptAnchors(messages, [r1, r2])).toEqual(new Map([[1, 'r1']]))

      const afterDelivery = [
        messages[0]!,
        messages[1]!,
        { ...messages[2]!, queued: false, deliveredAt: 245 }
      ]
      expect(promptAnchors(afterDelivery, [r1, r2])).toEqual(
        new Map([
          [1, 'r1'],
          [2, 'r2']
        ])
      )
    })
  })

  describe('dedupeThreadMessages & isDuplicateRunAgentMessage (t1690)', () => {
    const mkMsg = (over: Partial<TaskMessage> & Pick<TaskMessage, 'id' | 'role' | 'text'>): TaskMessage => ({
      taskId: 't1',
      runId: 'r1',
      event: null,
      detail: null,
      deliveredAt: null,
      ts: over.id * 100,
      attachments: [],
      ...over
    })

    it('drops exact, 8KB-truncated, and unstripped contract echoes for the same run', () => {
      const full = `I applied all fixes across Steps 1-4.\n\n${'Detailed verification note. '.repeat(320)}Root causes complete.`
      const exactDup = mkMsg({ id: 3, role: 'agent', text: full })
      const truncatedDup = mkMsg({ id: 4, role: 'agent', text: full.slice(0, 7998) })
      const contractDup = mkMsg({ id: 5, role: 'agent', text: `${full}\nTASK COMPLETE: Done.` })
      const boldContractDup = mkMsg({ id: 8, role: 'agent', text: `${full}\n**TASK COMPLETE:** Done.` })
      const decisionDup = mkMsg({ id: 6, role: 'agent', text: `${full}\nNEEDS DECISION: Which branch?` })
      const first = mkMsg({ id: 2, role: 'agent', text: full })

      expect(isDuplicateRunAgentMessage(first, exactDup)).toBe(true)
      expect(isDuplicateRunAgentMessage(first, truncatedDup)).toBe(true)
      expect(isDuplicateRunAgentMessage(first, contractDup)).toBe(true)
      expect(isDuplicateRunAgentMessage(first, boldContractDup)).toBe(true)
      expect(isDuplicateRunAgentMessage(first, decisionDup)).toBe(true)

      const completeMsg = mkMsg({ id: 7, role: 'agent', text: 'Done.', event: 'task_complete' as TaskMessage['event'] })
      expect(
        dedupeThreadMessages([first, completeMsg, truncatedDup, exactDup, contractDup, boldContractDup, decisionDup])
      ).toEqual([
        first,
        completeMsg
      ])
    })

    it('preserves distinct multi-message agent turns, attachments, different runs, and short prefixes', () => {
      const a = mkMsg({ id: 1, role: 'agent', text: 'Step 1 finished cleanly.' })
      const b = mkMsg({ id: 2, role: 'agent', text: 'Step 2 finished cleanly.' })
      const otherRun = mkMsg({ id: 3, role: 'agent', runId: 'r2', text: a.text })
      const withAttachment = mkMsg({
        id: 4,
        role: 'agent',
        text: a.text,
        attachments: [{ id: 'att1', messageId: 4, taskId: 't1', kind: 'file', mediaType: 'text/plain', file: 'a.txt', bytes: 1, width: null, height: null, createdAt: 1 }]
      })
      const shortPrefix = mkMsg({ id: 5, role: 'agent', text: 'Step 1 finished' })
      const sysMsg = mkMsg({ id: 6, role: 'system', text: a.text })

      expect(dedupeThreadMessages([a, b, otherRun, withAttachment, shortPrefix, sysMsg])).toEqual([
        a,
        b,
        otherRun,
        withAttachment,
        shortPrefix,
        sysMsg
      ])
    })
  })

  describe('suppressedLandingMessageIds (t1690)', () => {
    const mkMsg = (id: number, event: TaskMessage['event'] = null, role: TaskMessage['role'] = 'system'): TaskMessage => ({
      id,
      taskId: 't1',
      runId: null,
      role,
      text: event ?? 'text',
      event,
      detail: null,
      deliveredAt: null,
      ts: id * 100,
      attachments: []
    })

    it('suppresses only the active landing.started message while landing is true', () => {
      const msgs = [
        mkMsg(1, null, 'human'),
        mkMsg(2, 'landing.started'),
        mkMsg(3, 'landing.failed'),
        mkMsg(4, null, 'human'),
        mkMsg(5, 'landing.started')
      ]
      expect(suppressedLandingMessageIds(msgs, false)).toEqual(new Set())
      expect(suppressedLandingMessageIds(msgs, true)).toEqual(new Set([5]))

      const duringItems = buildThreadItems(msgs, [], false, true)
      expect(duringItems.map((it) => (it.kind === 'message' ? it.message.id : it.id))).toEqual([1, 2, 3, 4])

      const afterItems = buildThreadItems(msgs, [], false, false)
      expect(afterItems.map((it) => (it.kind === 'message' ? it.message.id : it.id))).toEqual([1, 2, 3, 4, 5])
    })
  })

  describe('runActivityAnchors (t1690)', () => {
    const mkMsg = (
      id: number,
      role: TaskMessage['role'],
      runId: string | null,
      event: TaskMessage['event'] = null
    ): TaskMessage => ({
      id,
      taskId: 't1',
      runId,
      role,
      text: `m${id}`,
      event,
      detail: null,
      deliveredAt: null,
      ts: id * 100,
      attachments: []
    })

    const mkRun = (id: string, count: number): Run =>
      ({
        id,
        activity: Array.from({ length: count }, (_, i) => ({ text: `step ${i}`, ts: i }))
      }) as Run

    it('attaches run activity to only the first prose agent bubble when prose and task_complete exist', () => {
      const msgs = [
        mkMsg(1, 'human', null),
        mkMsg(2, 'agent', 'r1', null),
        mkMsg(3, 'agent', 'r1', 'task_complete' as TaskMessage['event']),
        mkMsg(4, 'agent', 'r1', null)
      ]
      const anchors = runActivityAnchors(msgs, [mkRun('r1', 3)])
      expect([...anchors.keys()]).toEqual([2])
    })

    it('falls back to the first agent event message when no prose agent message exists', () => {
      const msgs = [
        mkMsg(1, 'system', 'r1', null),
        mkMsg(2, 'agent', 'r1', 'task_complete' as TaskMessage['event']),
        mkMsg(3, 'agent', 'r1', 'handoff' as TaskMessage['event'])
      ]
      const anchors = runActivityAnchors(msgs, [mkRun('r1', 2)])
      expect([...anchors.keys()]).toEqual([2])
    })

    it('falls back to the last system message when a run has no agent messages', () => {
      const msgs = [
        mkMsg(1, 'system', 'r1', 'worker.assigned'),
        mkMsg(2, 'system', 'r1', null)
      ]
      const anchors = runActivityAnchors(msgs, [mkRun('r1', 4)])
      expect([...anchors.keys()]).toEqual([2])
    })
  })
})
