import { describe, expect, it } from 'vitest'
import { bubbleSide, buildThreadItems, isPendingQueuedMessage, promptAnchors } from './threadbubble'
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
})
