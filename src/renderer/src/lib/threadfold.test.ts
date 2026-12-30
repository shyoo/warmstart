import { describe, expect, it } from 'vitest'
import type { TaskMessage } from '@shared/tasks'
import type { ThreadItem } from './threadbubble'
import { foldThreadItems } from './threadfold'

const msg = (
  id: number,
  over: Partial<TaskMessage> = {}
): ThreadItem => ({
  kind: 'message',
  message: {
    id,
    taskId: 't-fold',
    role: id % 2 === 1 ? 'human' : 'agent',
    text: `Message ${id}`,
    ts: 1_700_000_000_000 + id * 60_000,
    event: null,
    detail: null,
    runId: null,
    deliveredAt: 1_700_000_000_000 + id * 60_000,
    attachments: [],
    ...over
  }
})

const epochDivider = (id: number, epochNum: number): ThreadItem =>
  msg(id, {
    role: 'system',
    event: 'epoch.rolled_over',
    text: `Epoch ${epochNum} started — rolled over at 500k tokens`,
    detail: '## Brief\nLots of context'
  })

describe('foldThreadItems', () => {
  it('leaves short threads completely expanded', () => {
    const items = Array.from({ length: 12 }, (_, i) => msg(i + 1))
    const segments = foldThreadItems(items)
    expect(segments).toEqual([{ kind: 'items', key: 'all', items }])
  })

  it('folds middle turns on a long single-epoch thread while keeping opening prompt, recent tail, and live tail', () => {
    const items: ThreadItem[] = [
      ...Array.from({ length: 60 }, (_, i) => msg(i + 1)),
      { kind: 'activity', id: 'activity-live-0', lines: [{ text: 'working', ts: 999 }], isLiveTail: true }
    ]
    const segments = foldThreadItems(items, { foldAfter: 40, headKeep: 1, tailKeep: 12, minFold: 4 })
    expect(segments).toHaveLength(3)
    expect(segments[0]).toMatchObject({ kind: 'items' })
    expect((segments[0] as Extract<typeof segments[0], { kind: 'items' }>).items).toHaveLength(1)
    expect(segments[1]).toMatchObject({
      kind: 'fold',
      messageCount: 47,
      label: '47 earlier messages'
    })
    const tail = (segments[2] as Extract<typeof segments[2], { kind: 'items' }>).items
    expect(tail).toHaveLength(13) // 12 messages + live tail
    expect(tail.at(-1)).toMatchObject({ kind: 'activity', isLiveTail: true })
  })

  it('folds earlier epochs separately on multi-epoch threads and keeps opening prompt + recent tail visible', () => {
    const items: ThreadItem[] = [
      msg(1, { role: 'human', text: 'Opening prompt' }),
      ...Array.from({ length: 15 }, (_, i) => msg(i + 2)),
      epochDivider(17, 2),
      ...Array.from({ length: 14 }, (_, i) => msg(i + 18)),
      epochDivider(32, 3),
      ...Array.from({ length: 14 }, (_, i) => msg(i + 33)),
      epochDivider(47, 4),
      ...Array.from({ length: 5 }, (_, i) => msg(i + 48)),
      msg(53, { role: 'human', text: 'Queued follow-up', queued: true, deliveredAt: null })
    ]

    const segments = foldThreadItems(items, { foldAfter: 40, headKeep: 1, tailKeep: 12, minFold: 4 })
    expect(segments[0]).toMatchObject({ kind: 'items' })
    expect((segments[0] as Extract<typeof segments[0], { kind: 'items' }>).items[0]).toMatchObject({
      kind: 'message',
      message: { id: 1 }
    })

    const folds = segments.filter((s): s is Extract<typeof s, { kind: 'fold' }> => s.kind === 'fold')
    expect(folds.map((f) => [f.epochNum, f.messageCount, f.partial])).toEqual([
      [1, 15, false],
      [2, 15, false],
      [3, 9, true]
    ])
    expect(folds[0]!.label).toBe('Epoch 1 · 15 messages')
    expect(folds[1]!.label).toBe('Epoch 2 · 15 messages')
    expect(folds[2]!.label).toBe('Epoch 3 · 9 earlier messages')

    const tail = segments.at(-1) as Extract<typeof segments[0], { kind: 'items' }>
    expect(tail.kind).toBe('items')
    // 6 messages left in Epoch 3 + 6 in Epoch 4 + 1 queued follow-up
    expect(tail.items).toHaveLength(13)
    expect(tail.items.at(-1)).toMatchObject({ kind: 'message', message: { id: 53 } })
  })

  it('supports expanding a fold key in full and stepping back with revealedCounts', () => {
    const items = Array.from({ length: 60 }, (_, i) => msg(i + 1))
    const initial = foldThreadItems(items, { foldAfter: 40, headKeep: 1, tailKeep: 10, minFold: 4 })
    const foldKey = initial.find((s) => s.kind === 'fold')!.key

    const stepped = foldThreadItems(items, {
      foldAfter: 40,
      headKeep: 1,
      tailKeep: 10,
      minFold: 4,
      revealedCounts: new Map([[foldKey, 20]])
    })
    const steppedFold = stepped.find((s) => s.kind === 'fold')!
    expect(steppedFold.messageCount).toBe(29)
    expect(steppedFold.label).toBe('29 earlier messages')

    const expanded = foldThreadItems(items, {
      foldAfter: 40,
      headKeep: 1,
      tailKeep: 10,
      minFold: 4,
      expandedKeys: new Set([foldKey])
    })
    expect(expanded.some((s) => s.kind === 'fold')).toBe(false)
    expect(expanded.flatMap((s) => s.items)).toHaveLength(60)
  })
})
