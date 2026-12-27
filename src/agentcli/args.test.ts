import { describe, expect, it } from 'vitest'
import { workerTools, type WorkerToolIo } from '../mcp/workertools.js'
import { flagName, flagsOf, parseArgs, toolHelp, toolNamed, usage, validateArgs } from './args.js'

/**
 * `warmstart-agent`'s command line, read off the same schemas the MCP server registers.
 *
 * ⚠️ The tools under test are the real worker tier, not fixtures: if a tool gains, loses or renames
 * an argument, this is where the helper's spelling of it is pinned.
 */

const sent: Array<{ method: string; params: unknown }> = []
const io: WorkerToolIo = {
  sessionId: '',
  rpc: async (method, params) => {
    sent.push({ method, params })
    return { ok: true, reply: 'ok' } as never
  },
  held: async (_extra, method, params) => {
    sent.push({ method, params })
    return { ok: true, reply: 'ok' } as never
  }
}
const tools = workerTools(io)

function tool(name: string) {
  const found = toolNamed(tools, name)
  if (!found) throw new Error(`no tool ${name}`)
  return found
}

describe('the tools', () => {
  it('are the whole worker tier, and approve is not among them', () => {
    // ⛔ `approve` is the permission-prompt hook, which no shell helper can be.
    expect(tools.map((t) => t.name).sort()).toEqual(
      [
        'ask_human',
        'await_human',
        'checkpoint',
        'debate_round',
        'delegation_status',
        'directory_add',
        'handoff',
        'land_work',
        'project_add',
        'project_list',
        'project_settings',
        'project_settings_update',
        'request_directory',
        'subtask_brief',
        'subtask_brief_alarm',
        'task_complete',
        'task_create',
        'task_depend',
        'task_list',
        'task_modify',
        'task_read',
        'task_resume',
        'task_split'
      ].sort()
    )
  })

  it('are found by any spelling of their name', () => {
    expect(toolNamed(tools, 'task-complete')?.name).toBe('task_complete')
    expect(toolNamed(tools, 'TASK_COMPLETE')?.name).toBe('task_complete')
    expect(toolNamed(tools, 'delete_task')).toBeUndefined()
  })
})

describe('reading a command line', () => {
  it('takes one positional as the first required text argument', () => {
    const parsed = parseArgs(tool('task_complete'), ['Fixed the parser', '--pr-title', 'Fix parser'])
    expect(parsed).toEqual({ ok: true, args: { summary: 'Fixed the parser', pr_title: 'Fix parser' } })
  })

  it('reads --flag=value and the snake spelling alike', () => {
    const parsed = parseArgs(tool('task_complete'), ['--summary=done', '--pr_body', 'body'])
    expect(parsed).toEqual({ ok: true, args: { summary: 'done', pr_body: 'body' } })
  })

  it('repeats a list flag, so a question gets its options as buttons', () => {
    const parsed = parseArgs(tool('ask_human'), ['Which parser?', '--option', 'Hand-written', '--option', 'Generated', '--multi-select'])
    expect(parsed).toEqual({
      ok: true,
      args: { question: 'Which parser?', options: ['Hand-written', 'Generated'], multi_select: true }
    })
  })

  it('reads numbers as numbers', () => {
    const parsed = parseArgs(tool('task_depend'), ['--task', '12', '--depends-on', '11'])
    expect(parsed).toEqual({ ok: true, args: { task: 12, depends_on: 11 } })
    expect(parseArgs(tool('task_depend'), ['--task', 'twelve']).ok).toBe(false)
  })

  it('parses cross-project flags for task_create', () => {
    const parsed = parseArgs(tool('task_create'), [
      'Guard EXIF orientation tag',
      '--project',
      'photo_keeper',
      '--priority',
      'P1',
      '--prompt',
      'Handle empty EXIF map without throwing.'
    ])
    expect(parsed).toEqual({
      ok: true,
      args: {
        title: 'Guard EXIF orientation tag',
        project: 'photo_keeper',
        priority: 'P1',
        prompt: 'Handle empty EXIF map without throwing.'
      }
    })
    expect(validateArgs(tool('task_create'), parsed.ok ? parsed.args : {})).toBeNull()
  })

  it('preserves multi-line prompts with bullets, quotes, backticks, and Unicode verbatim', () => {
    const prompt = [
      'Upgrade `gemini_asset_generator` with three deliverables:',
      '- **Gemini Image (`이미지`):** expose `가로세로 비율` & "quotes" | %TEMP%',
      '- **Google Flow:** keep `warnings: []` check.'
    ].join('\n')
    const parsed = parseArgs(tool('task_create'), [
      'Upgrade Gemini 4 & Flow',
      '--project',
      'gemini_asset_generator',
      '--prompt',
      prompt
    ])
    expect(parsed).toEqual({
      ok: true,
      args: {
        title: 'Upgrade Gemini 4 & Flow',
        project: 'gemini_asset_generator',
        prompt
      }
    })
  })

  it('takes a nested structure as JSON, and says so when it is not', () => {
    const pieces = [{ instruction: 'Write the parser', depends_on: [] }]
    const parsed = parseArgs(tool('task_split'), ['--pieces', JSON.stringify(pieces)])
    expect(parsed).toEqual({ ok: true, args: { pieces } })
    const bad = parseArgs(tool('task_split'), ['--pieces', 'write the parser'])
    expect(bad.ok).toBe(false)
  })

  it('merges --json under nothing and over nothing it was not given', () => {
    const parsed = parseArgs(tool('await_human'), ['--json', '{"reason":"yours now","state":"half done"}'])
    expect(parsed).toEqual({ ok: true, args: { reason: 'yours now', state: 'half done' } })
  })

  it('hands --args-file back to the caller rather than reading the disk', () => {
    const parsed = parseArgs(tool('task_split'), ['--args-file', '-'])
    expect(parsed).toEqual({ ok: true, args: {}, argsFile: '-' })
  })

  it('refuses a flag the tool does not have, naming the help that lists them', () => {
    const parsed = parseArgs(tool('handoff'), ['--force'])
    expect(parsed.ok).toBe(false)
    if (!parsed.ok) expect(parsed.error).toContain('warmstart-agent help handoff')
  })

  it('refuses a second positional instead of guessing which argument it was', () => {
    expect(parseArgs(tool('task_complete'), ['one', 'two']).ok).toBe(false)
  })
})

describe('checking against the schema', () => {
  it('names a missing required argument by its flag', () => {
    expect(validateArgs(tool('handoff'), {})).toContain('--note')
    expect(validateArgs(tool('handoff'), { note: 'x' })).toBeNull()
  })

  it('refuses a finish policy the tool does not offer', () => {
    expect(validateArgs(tool('land_work'), { finishPolicy: 'force-push' })).toContain('--finish-policy')
  })
})

describe('calling through', () => {
  it('sends the same RPC the MCP server would, with the approval card when given one', async () => {
    sent.length = 0
    await tool('task_split').handler({ approval: '0123abcd' })
    expect(sent).toEqual([{ method: 'agent.split', params: { sessionId: '', approval: '0123abcd', pieces: [] } }])
  })

  it('forwards project_list and cross-project task_create and formats their answers', async () => {
    const mockIo: WorkerToolIo = {
      sessionId: 'sess-1',
      rpc: async (method, params) => {
        if (method === 'agent.projectList') {
          return [{ id: 'p2', name: 'photo_keeper', root: 'C:\\Dev\\photo_keeper', vcs: 'git', current: false }] as never
        }
        if (method === 'agent.createTask') {
          const p = params as { title: string; project?: string; priority?: string }
          if (p.project === 'bad') {
            return { ok: false, reason: 'no active project matches "bad".' } as never
          }
          if (p.project === 'boom') {
            throw new Error('daemon unavailable')
          }
          return { ok: true, seq: 1466, projectName: 'photo_keeper', status: 'ready' } as never
        }
        return { ok: true } as never
      },
      held: async () => ({ ok: true, reply: 'ok' }) as never
    }
    const localTools = workerTools(mockIo)
    const listTool = toolNamed(localTools, 'project_list')!
    const createTool = toolNamed(localTools, 'task_create')!

    const listed = await listTool.handler({})
    expect(listed.content[0]?.text).toContain('photo_keeper')

    const filed = await createTool.handler({
      title: 'Fix EXIF crash',
      project: 'photo_keeper',
      priority: 'P1',
      prompt: 'Details'
    })
    expect(filed.content[0]?.text).toBe('Filed as t1466 in photo_keeper (ready).')

    const refused = await createTool.handler({ title: 'X', project: 'bad' })
    expect(refused.content[0]?.text).toContain('Not filed: no active project matches "bad"')

    const errored = await createTool.handler({ title: 'X', project: 'boom' })
    expect(errored.isError).toBe(true)
    expect(errored.content[0]?.text).toContain('daemon unavailable')
  })

  it('parses and forwards directory_add, project_add, and project_settings_update', async () => {
    const calls: Array<{ method: string; params: unknown }> = []
    const localTools = workerTools({
      sessionId: 's1',
      rpc: async (method, params) => {
        calls.push({ method, params })
        return { ok: true, reply: 'done' } as never
      },
      held: async () => ({ ok: true, reply: 'ok' }) as never
    })

    const dirTool = toolNamed(localTools, 'directory_add')!
    const dirParsed = parseArgs(dirTool, ['C:\\Dev\\site', '--create', 'true', '--restart', 'false', '--state', 'halfway'])
    expect(dirParsed.ok).toBe(true)
    if (dirParsed.ok) await dirTool.handler(dirParsed.args)
    expect(calls.at(-1)).toEqual({
      method: 'agent.addDirectory',
      params: { sessionId: 's1', path: 'C:\\Dev\\site', create: true, restart: false, state: 'halfway' }
    })

    const addTool = toolNamed(localTools, 'project_add')!
    const addParsed = parseArgs(addTool, [
      'C:\\Dev\\site',
      '--name', 'site',
      '--init-vcs', 'git',
      '--check', 'npm test',
      '--finish', 'commit-and-merge',
      '--grant-directory'
    ])
    expect(addParsed.ok).toBe(true)
    if (addParsed.ok) await addTool.handler(addParsed.args)
    expect(calls.at(-1)).toEqual({
      method: 'agent.projectAdd',
      params: {
        sessionId: 's1',
        root: 'C:\\Dev\\site',
        name: 'site',
        initVcs: 'git',
        checks: ['npm test'],
        policy: { finish: 'commit-and-merge' },
        grantDirectory: true
      }
    })

    const updTool = toolNamed(localTools, 'project_settings_update')!
    const updParsed = parseArgs(updTool, [
      '--project', 'site',
      '--name', 'site-v2',
      '--finish', 'commit-only',
      '--pool-size', '2',
      '--check', 'npm run build',
      '--post-landing', 'echo ok'
    ])
    expect(updParsed.ok).toBe(true)
    if (updParsed.ok) await updTool.handler(updParsed.args)
    expect(calls.at(-1)).toEqual({
      method: 'agent.projectUpdateSettings',
      params: {
        sessionId: 's1',
        project: 'site',
        name: 'site-v2',
        checks: ['npm run build'],
        postLanding: ['echo ok'],
        policy: { finish: 'commit-only', poolSize: 2 }
      }
    })
  })
})

describe('help', () => {
  it('lists every tool and says that a call needing a person ends the run', () => {
    const text = usage(tools)
    for (const t of tools) expect(text).toContain(t.name)
    expect(text).toMatch(/ENDS this run/)
  })

  it('shows each flag once, aliases folded', () => {
    const specs = flagsOf(tool('task_complete').config.inputSchema)
    expect(specs.map((s) => s.flag)).toEqual(['--summary', '--pr-title', '--pr-body'])
    expect(toolHelp(tool('land_work'))).toContain('<commit-and-merge|commit-and-push|pull-request>')
    expect(flagName('dependsOn')).toBe('--depends-on')
    expect(flagsOf(tool('ask_human').config.inputSchema).map((s) => s.flag)).toContain('--option')
    expect(parseArgs(tool('ask_human'), ['q', '--options', 'A'])).toEqual({ ok: true, args: { question: 'q', options: ['A'] } })
    expect(toolHelp(tool('task_create'))).toContain('--args-file')
    expect(toolHelp(tool('task_create'))).toContain('--not-before <text>')
  })
})

describe('scheduled task_create (t1615)', () => {
  it('parses ISO-8601, relative, and epoch-ms strings via --not-before', () => {
    for (const value of ['2026-12-27T10:00:00-08:00', '+2h', '1798394400000']) {
      const parsed = parseArgs(tool('task_create'), ['Remind me', '--not-before', value])
      expect(parsed).toEqual({
        ok: true,
        args: { title: 'Remind me', not_before: value }
      })
      expect(validateArgs(tool('task_create'), parsed.ok ? parsed.args : {})).toBeNull()
    }
  })

  it('converts not_before to numeric notBefore, rejects invalid values, and formats scheduled reply', async () => {
    const calls: Array<{ method: string; params: unknown }> = []
    const scheduledMs = Date.parse('2026-12-27T18:00:00.000Z')
    const localTools = workerTools({
      sessionId: 's1',
      rpc: async (method, params) => {
        calls.push({ method, params })
        return {
          ok: true,
          seq: 1615,
          projectName: 'taxreturn4all',
          status: 'scheduled',
          notBefore: scheduledMs
        } as never
      },
      held: async () => ({ ok: true } as never)
    })
    const createTool = toolNamed(localTools, 'task_create')!

    const bad = await createTool.handler({ title: 'Bad schedule', not_before: '2026-02-31T10:00:00Z' })
    expect(bad.content[0]?.text).toContain('Not filed:')
    expect(calls).toHaveLength(0)

    const good = await createTool.handler({ title: 'Post showcase', not_before: '2026-12-27T10:00:00-08:00' })
    expect(calls).toEqual([
      {
        method: 'agent.createTask',
        params: {
          sessionId: 's1',
          title: 'Post showcase',
          notBefore: scheduledMs
        }
      }
    ])
    expect(good.content[0]?.text).toBe(
      'Filed as t1615 in taxreturn4all (scheduled for 2026-12-27T18:00:00.000Z).'
    )

    const rel = await createTool.handler({ title: 'Soon', not_before: '+2h' })
    expect(rel.content[0]?.text).toContain('scheduled for')
    expect((calls.at(-1)?.params as { notBefore: number }).notBefore).toBeGreaterThan(Date.now() + 3_600_000)
  })
})

describe('task_list, task_resume, and task_modify (t1694)', () => {
  it('parses CLI flags and forwards RPC payloads cleanly', async () => {
    const parsedList = parseArgs(tool('task_list'), ['--project', 'all', '--status', 'awaiting_human', '--limit', '10'])
    expect(parsedList).toEqual({
      ok: true,
      args: { project: 'all', status: 'awaiting_human', limit: 10 }
    })

    const parsedResume = parseArgs(tool('task_resume'), [
      't1685',
      '--action',
      'resolve_retry',
      '--worker',
      'CodexFirst',
      '--message',
      'Retry after rebase'
    ])
    expect(parsedResume).toEqual({
      ok: true,
      args: {
        task: 't1685',
        action: 'resolve_retry',
        worker: 'CodexFirst',
        message: 'Retry after rebase'
      }
    })

    const parsedModify = parseArgs(tool('task_modify'), [
      't1686',
      '--priority',
      'P0',
      '--not-before',
      'clear',
      '--add-depends-on',
      't1684',
      '--add-depends-on',
      't1685',
      '--remove-depends-on',
      't1680',
      '--tag',
      'tier:high'
    ])
    expect(parsedModify).toEqual({
      ok: true,
      args: {
        task: 't1686',
        priority: 'P0',
        not_before: 'clear',
        add_depends_on: ['t1684', 't1685'],
        remove_depends_on: ['t1680'],
        tags: ['tier:high']
      }
    })

    const calls: Array<{ method: string; params: unknown; held?: boolean }> = []
    const localTools = workerTools({
      sessionId: 's-1694',
      rpc: async (method, params) => {
        calls.push({ method, params })
        return { ok: true, reply: 'ok', tasks: [], total: 0 } as never
      },
      held: async (_extra, method, params) => {
        calls.push({ method, params, held: true })
        return { ok: true, reply: 'ok' } as never
      }
    })

    await toolNamed(localTools, 'task_list')!.handler({ project: 'all', status: 'paused_user', limit: 25 })
    await toolNamed(localTools, 'task_resume')!.handler({ task: 't1685', action: 'land', message: 'go' })
    await toolNamed(localTools, 'task_modify')!.handler({
      task: 't1686',
      priority: 'P1',
      not_before: 'clear',
      objective: 'economy',
      add_depends_on: ['t1684']
    })

    expect(calls[0]).toEqual({
      method: 'agent.taskList',
      params: { sessionId: 's-1694', project: 'all', status: 'paused_user', limit: 25 }
    })
    expect(calls[1]).toEqual({
      method: 'agent.taskResume',
      held: true,
      params: { sessionId: 's-1694', task: 't1685', action: 'land', message: 'go' }
    })
    expect(calls[2]).toEqual({
      method: 'agent.taskModify',
      params: {
        sessionId: 's-1694',
        task: 't1686',
        priority: 'P1',
        notBefore: null,
        objective: 'economy',
        addDependsOn: ['t1684']
      }
    })
  })
})
