import { describe, expect, it } from 'vitest'
import { hasMarkdown, inlineSpans, markdownBlocks } from './markdown'

describe('inline runs', () => {
  it('leaves prose with no markup as a single text run', () => {
    expect(inlineSpans('nothing to set here')).toEqual([
      { kind: 'text', text: 'nothing to set here' }
    ])
  })

  it('sets the constructs an agent actually writes', () => {
    expect(inlineSpans('**So the order is:** run `npm test` first')).toEqual([
      { kind: 'strong', text: 'So the order is:' },
      { kind: 'text', text: ' run ' },
      { kind: 'code', text: 'npm test' },
      { kind: 'text', text: ' first' }
    ])
  })

  it('lets a code span win over emphasis inside it', () => {
    // ⛔ `**` inside backticks is two asterisks. The alternation order is what guarantees this.
    expect(inlineSpans('try `a ** b` now')).toEqual([
      { kind: 'text', text: 'try ' },
      { kind: 'code', text: 'a ** b' },
      { kind: 'text', text: ' now' }
    ])
  })

  it('is total: the text survives whatever it does to it', () => {
    // ⛔ Concatenating every run back, minus the fences, is the input. The spaces belong to the
    //    plain runs, so this is a join with nothing between them.
    const source = 'a **b** c `d` e *f* g ~~h~~'
    expect(inlineSpans(source).map((s) => s.text).join('')).toBe('a b c d e f g h')
  })

  it('never swallows a line: an unmatched marker prints itself', () => {
    const spans = inlineSpans('2 * 3 is not emphasis\nand nor is this')
    expect(spans).toEqual([{ kind: 'text', text: '2 * 3 is not emphasis\nand nor is this' }])
  })

  it('takes safe links (http, https, mailto, file, vscode) and refuses unsafe schemes', () => {
    expect(inlineSpans('see [the docs](https://example.com/x)')).toEqual([
      { kind: 'text', text: 'see ' },
      { kind: 'link', text: 'the docs', href: 'https://example.com/x' }
    ])
    // ⛔ The whole point of whitelisting at the parse: this is text, and has no `href` to forget
    //    to check downstream.
    const unsafe = inlineSpans('[click](javascript:alert(1))')
    expect(unsafe.every((s) => s.kind === 'text')).toBe(true)
    expect(unsafe.map((s) => s.text).join('')).toBe('[click](javascript:alert(1))')
    expect(inlineSpans('[click](data:text/html,evil)').every((s) => s.kind === 'text')).toBe(true)
    expect(inlineSpans('[x](file:///C:/project/file.ts)')).toEqual([
      { kind: 'link', text: 'x', href: 'file:///C:/project/file.ts' }
    ])
  })

  it('parses formatted code labels and file links in agent replies (t1330)', () => {
    expect(
      inlineSpans(
        '1. Root Cause 1: [`repoCandidatePrompt`](file:///C:/Users/Sunghwan%20Yoo/AppData/Local/warmstart/workspaces/interviewprep-1ec5d1eed89c/ws1/src/server/interview-demo.ts#L90-L115) Explicitly'
      )
    ).toEqual([
      { kind: 'text', text: '1. Root Cause 1: ' },
      {
        kind: 'link',
        text: '`repoCandidatePrompt`',
        href: 'file:///C:/Users/Sunghwan%20Yoo/AppData/Local/warmstart/workspaces/interviewprep-1ec5d1eed89c/ws1/src/server/interview-demo.ts#L90-L115',
        children: [{ kind: 'code', text: 'repoCandidatePrompt' }]
      },
      { kind: 'text', text: ' Explicitly' }
    ])
    expect(
      inlineSpans('[InterviewService.runDemo()](file:///C:/path/file.ts#L10)')
    ).toEqual([
      {
        kind: 'link',
        text: 'InterviewService.runDemo()',
        href: 'file:///C:/path/file.ts#L10'
      }
    ])
    expect(
      inlineSpans('[link with spaces](file:///C:/Users/Sunghwan Yoo/file.ts)')
    ).toEqual([
      {
        kind: 'link',
        text: 'link with spaces',
        href: 'file:///C:/Users/Sunghwan Yoo/file.ts'
      }
    ])
    expect(
      inlineSpans('[link with parens](https://en.wikipedia.org/wiki/Foo_(bar))')
    ).toEqual([
      {
        kind: 'link',
        text: 'link with parens',
        href: 'https://en.wikipedia.org/wiki/Foo_(bar)'
      }
    ])
  })

  it('parses links and formatted children inside bold, italic, and strikethrough spans', () => {
    expect(
      inlineSpans(
        '**Clickable Options ([Warmup.tsx](file:///C:/repo/Warmup.tsx#L160-L224), [warmup.css](file:///C:/repo/warmup.css#L1-L5)):**'
      )
    ).toEqual([
      {
        kind: 'strong',
        text: 'Clickable Options ([Warmup.tsx](file:///C:/repo/Warmup.tsx#L160-L224), [warmup.css](file:///C:/repo/warmup.css#L1-L5)):',
        children: [
          { kind: 'text', text: 'Clickable Options (' },
          { kind: 'link', text: 'Warmup.tsx', href: 'file:///C:/repo/Warmup.tsx#L160-L224' },
          { kind: 'text', text: ', ' },
          { kind: 'link', text: 'warmup.css', href: 'file:///C:/repo/warmup.css#L1-L5' },
          { kind: 'text', text: '):' }
        ]
      }
    ])
    expect(inlineSpans('*see [docs](https://example.com) and `code`*')).toEqual([
      {
        kind: 'em',
        text: 'see [docs](https://example.com) and `code`',
        children: [
          { kind: 'text', text: 'see ' },
          { kind: 'link', text: 'docs', href: 'https://example.com' },
          { kind: 'text', text: ' and ' },
          { kind: 'code', text: 'code' }
        ]
      }
    ])
    expect(inlineSpans('~~old [ref](https://example.com)~~')).toEqual([
      {
        kind: 'strike',
        text: 'old [ref](https://example.com)',
        children: [
          { kind: 'text', text: 'old ' },
          { kind: 'link', text: 'ref', href: 'https://example.com' }
        ]
      }
    ])
  })

  it('ignores intra-word underscores so snake_case names do not swallow links or identifiers', () => {
    expect(
      inlineSpans('See audit_warmups.ts, AI_STEER_ITEMS, and [check_warmup_flow.py](file:///C:/x/check_warmup_flow.py)')
    ).toEqual([
      { kind: 'text', text: 'See audit_warmups.ts, AI_STEER_ITEMS, and ' },
      { kind: 'link', text: 'check_warmup_flow.py', href: 'file:///C:/x/check_warmup_flow.py' }
    ])
    expect(inlineSpans('and _still italic_ here')).toEqual([
      { kind: 'text', text: 'and ' },
      { kind: 'em', text: 'still italic' },
      { kind: 'text', text: ' here' }
    ])
  })

  it('handles bracketed code labels and prevents nested links inside bold link labels', () => {
    expect(inlineSpans('[`items[0]`](file:///C:/a.ts)')).toEqual([
      {
        kind: 'link',
        text: '`items[0]`',
        href: 'file:///C:/a.ts',
        children: [{ kind: 'code', text: 'items[0]' }]
      }
    ])
    expect(inlineSpans('[**see https://inner.test**](https://outer.test)')).toEqual([
      {
        kind: 'link',
        text: '**see https://inner.test**',
        href: 'https://outer.test',
        children: [{ kind: 'strong', text: 'see https://inner.test' }]
      }
    ])
  })

  it('makes a bare URL a link, without the punctuation that ends its sentence (t401)', () => {
    const url = 'https://github.com/shyoo/awardtracker/pull/141'
    expect(inlineSpans(`Pull request opened for \`abc12345\` into \`main\`: ${url}`)).toEqual([
      { kind: 'text', text: 'Pull request opened for ' },
      { kind: 'code', text: 'abc12345' },
      { kind: 'text', text: ' into ' },
      { kind: 'code', text: 'main' },
      { kind: 'text', text: ': ' },
      { kind: 'link', text: url, href: url }
    ])
    expect(inlineSpans(`See ${url}.`)).toEqual([
      { kind: 'text', text: 'See ' },
      { kind: 'link', text: url, href: url },
      { kind: 'text', text: '.' }
    ])
    expect(inlineSpans(`(see ${url})`)[1]).toEqual({ kind: 'link', text: url, href: url })
    expect(inlineSpans('https://en.wikipedia.org/wiki/Foo_(bar)')[0]?.href).toBe('https://en.wikipedia.org/wiki/Foo_(bar)')
    // ⛔ Only http(s) is ever bare-linked; nothing else becomes an href this way.
    expect(inlineSpans('javascript:alert(1) and file:///C:/x').every((s) => s.kind === 'text')).toBe(true)
    // A URL inside a code span stays code.
    expect(inlineSpans(`\`${url}\``)).toEqual([{ kind: 'code', text: url }])
  })
})

describe('blocks', () => {
  it('reads the shape of a real agent reply', () => {
    const blocks = markdownBlocks(
      ['## Yes — macOS', '', 'Two things changed:', '', '- a red check', '- a green one', ''].join('\n')
    )
    expect(blocks.map((b) => b.kind)).toEqual(['heading', 'paragraph', 'list'])
    expect(blocks[0]).toMatchObject({ kind: 'heading', level: 2 })
    expect(blocks[2]).toMatchObject({ kind: 'list', ordered: false })
    expect(blocks[2]?.kind === 'list' && blocks[2].items).toHaveLength(2)
  })

  it('keeps line breaks inside a paragraph, because a chat message meant them', () => {
    const blocks = markdownBlocks('one line\nand another')
    expect(blocks).toHaveLength(1)
    expect(blocks[0]).toMatchObject({
      kind: 'paragraph',
      spans: [{ kind: 'text', text: 'one line\nand another' }]
    })
  })

  it('parses nothing inside a fence and keeps its newlines', () => {
    const blocks = markdownBlocks(['before', '', '```ts', 'const a = `**x**`', '', 'b', '```'].join('\n'))
    expect(blocks[1]).toEqual({ kind: 'code', lang: 'ts', text: 'const a = `**x**`\n\nb' })
  })

  it('runs an unterminated fence to the end rather than failing', () => {
    // ⚠️ An agent's reply can be cut off mid-block; half a code block is the honest rendering.
    const blocks = markdownBlocks('```\nhalf a thing')
    expect(blocks).toEqual([{ kind: 'code', lang: null, text: 'half a thing' }])
  })

  it('numbers an ordered list from where the author started it', () => {
    const blocks = markdownBlocks(['3. third', '4. fourth'].join('\n'))
    expect(blocks[0]).toMatchObject({ kind: 'list', ordered: true, start: 3 })
  })

  it('starts a second list when the kind changes rather than renumbering one', () => {
    const blocks = markdownBlocks(['- a', '1. b'].join('\n'))
    expect(blocks.map((b) => b.kind)).toEqual(['list', 'list'])
  })

  it('records how far a nested item was indented without inventing a nested list', () => {
    const blocks = markdownBlocks(['- top', '  - under', '      - deep'].join('\n'))
    const list = blocks[0]
    expect(list?.kind === 'list' && list.items.map((i) => i.depth)).toEqual([0, 1, 3])
  })

  it('reads a rule as a rule and not as a one-item list', () => {
    expect(markdownBlocks('---')).toEqual([{ kind: 'rule' }])
    expect(markdownBlocks('***')).toEqual([{ kind: 'rule' }])
  })

  it('joins the lines of a quote and drops the markers', () => {
    const blocks = markdownBlocks(['> one', '> two'].join('\n'))
    expect(blocks[0]).toMatchObject({ kind: 'quote', spans: [{ kind: 'text', text: 'one\ntwo' }] })
  })

  it('renders the daemon’s own system lines as what they were written as', () => {
    const blocks = markdownBlocks('Landed as `5ebb3b42` onto `main` — local only, **not pushed**')
    expect(blocks).toHaveLength(1)
    const spans = blocks[0]?.kind === 'paragraph' ? blocks[0].spans : []
    expect(spans.filter((s) => s.kind === 'code').map((s) => s.text)).toEqual(['5ebb3b42', 'main'])
    expect(spans.some((s) => s.kind === 'strong' && s.text === 'not pushed')).toBe(true)
  })

  it('says when a message would read identically either way', () => {
    expect(hasMarkdown('just some words')).toBe(false)
    expect(hasMarkdown('words with a `ref`')).toBe(true)
    expect(hasMarkdown('# a heading')).toBe(true)
  })

  it('survives an empty message', () => {
    expect(markdownBlocks('')).toEqual([])
    expect(inlineSpans('')).toEqual([])
  })
})

describe('tables (t908)', () => {
  const table = [
    '| Time | Who | What |',
    '|---|:-:|--:|',
    '| 18:03 | you | **Proposal** |',
    '| 19:19 | them | `ok` |'
  ].join('\n')

  it('reads a header, a delimiter row and its rows as one table', () => {
    const blocks = markdownBlocks(`before\n\n${table}\n\nafter`)
    expect(blocks.map((b) => b.kind)).toEqual(['paragraph', 'table', 'paragraph'])
    const t = blocks[1]
    if (t?.kind !== 'table') throw new Error('not a table')
    expect(t.align).toEqual([null, 'center', 'right'])
    expect(t.header.map((c) => c[0]?.text)).toEqual(['Time', 'Who', 'What'])
    expect(t.rows).toHaveLength(2)
    expect(t.rows[0]?.[2]).toEqual([{ kind: 'strong', text: 'Proposal' }])
    expect(t.rows[1]?.[2]).toEqual([{ kind: 'code', text: 'ok' }])
  })

  it('needs no blank line before the table and ends at the first line with no pipe', () => {
    const blocks = markdownBlocks(`The comment history:\n${table}\nThe answer you remember.`)
    expect(blocks.map((b) => b.kind)).toEqual(['paragraph', 'table', 'paragraph'])
  })

  it('pads a short row and cuts a long one to the header width', () => {
    const t = markdownBlocks('| a | b |\n|---|---|\n| 1 |\n| 1 | 2 | 3 |')[0]
    if (t?.kind !== 'table') throw new Error('not a table')
    expect(t.rows.map((r) => r.length)).toEqual([2, 2])
    expect(t.rows[0]?.[1]).toEqual([])
  })

  it('takes an escaped pipe as text and splits on a bare one', () => {
    const t = markdownBlocks('| a | b |\n|---|---|\n| x \\| y | z |')[0]
    if (t?.kind !== 'table') throw new Error('not a table')
    expect(t.rows[0]?.[0]).toEqual([{ kind: 'text', text: 'x | y' }])
    expect(t.rows[0]?.[1]).toEqual([{ kind: 'text', text: 'z' }])
  })

  it('works without the outer pipes', () => {
    expect(markdownBlocks('a | b\n--|--\n1 | 2')[0]?.kind).toBe('table')
  })

  it('leaves a line with a pipe, or a mismatched delimiter, as the prose it was', () => {
    expect(markdownBlocks('a | b').map((b) => b.kind)).toEqual(['paragraph'])
    expect(markdownBlocks('a | b | c\n|---|---|').map((b) => b.kind)).toEqual(['paragraph'])
    // ⚠️ `---` carries no pipe, so it is still a rule and never a delimiter row.
    expect(markdownBlocks('a | b\n---').map((b) => b.kind)).toEqual(['paragraph', 'rule'])
  })

  it('never reads a table inside a code fence', () => {
    expect(markdownBlocks('```\n' + table + '\n```').map((b) => b.kind)).toEqual(['code'])
  })

  it('makes hasMarkdown true', () => {
    expect(hasMarkdown(table)).toBe(true)
  })
})

describe('artifact paths and links', () => {
  it('parses plain text markdown paths into artifact spans (t1058)', () => {
    const text = 'Please review transient_docs/cloudland_intro_plan_2026-10-10.md (committed as 5bae93b)'
    const spans = inlineSpans(text)
    expect(spans).toEqual([
      { kind: 'text', text: 'Please review ' },
      {
        kind: 'artifact',
        text: 'transient_docs/cloudland_intro_plan_2026-10-10.md',
        path: 'transient_docs/cloudland_intro_plan_2026-10-10.md'
      },
      { kind: 'text', text: ' (committed as 5bae93b)' }
    ])
  })

  it('parses markdown links with relative .md paths as artifacts', () => {
    const text = 'Read [the plan](transient_docs/plan.md) before continuing'
    expect(inlineSpans(text)).toEqual([
      { kind: 'text', text: 'Read ' },
      { kind: 'artifact', text: 'the plan', path: 'transient_docs/plan.md' },
      { kind: 'text', text: ' before continuing' }
    ])
  })

  it('parses backticked .md paths as artifacts', () => {
    const text = 'Check `docs/testing.md` for guidance'
    expect(inlineSpans(text)).toEqual([
      { kind: 'text', text: 'Check ' },
      { kind: 'artifact', text: 'docs/testing.md', path: 'docs/testing.md' },
      { kind: 'text', text: ' for guidance' }
    ])
  })

  it('leaves non-markdown backticks as ordinary code spans', () => {
    expect(inlineSpans('run `npm test` and check `src/daemon/tasks.ts`')).toEqual([
      { kind: 'text', text: 'run ' },
      { kind: 'code', text: 'npm test' },
      { kind: 'text', text: ' and check ' },
      { kind: 'code', text: 'src/daemon/tasks.ts' }
    ])
  })

  it('refuses unsafe paths with traversal or absolute schemes for artifacts', () => {
    expect(inlineSpans('[bad](../secret.md)')[0]?.kind).toBe('text')
    // Absolute file: URLs become links, not workspace artifacts
    expect(inlineSpans('[doc](file:///C:/secret.md)')[0]?.kind).toBe('link')
  })
})

describe('non-backtracking link scanner', () => {
  it('handles truncated t1852 MSG 23509 link without stalling', () => {
    const msg =
      'Created the `main` bookmark at `7562a391` (verified present in both `jj bookmark list` and `git show-ref` as `refs/heads/main`) and re-submitted `task_complete` to land [design.md](file:///C:/Dev/keylease_workspaces/ws1/docs/de'
    const t0 = performance.now()
    const spans = inlineSpans(msg)
    expect(performance.now() - t0).toBeLessThan(50)
    expect(spans.some((s) => s.kind === 'artifact' && s.path === 'design.md')).toBe(true)
    expect(spans.map((s) => s.text).join('')).toContain('(file:///C:/Dev/keylease_workspaces/ws1/docs/de')
  })

  it('parses adversarial unclosed links and brackets in linear time', () => {
    const cases = [
      '[x](' + 'a'.repeat(5000),
      '[x](' + '(a)'.repeat(2000),
      '[' + '`a`'.repeat(2000),
      '['.repeat(10000),
      '[x]('.repeat(2000)
    ]
    for (const input of cases) {
      const t0 = performance.now()
      inlineSpans(input)
      expect(performance.now() - t0).toBeLessThan(50)
    }
  })

  it('merges adjacent text around non-link brackets', () => {
    expect(hasMarkdown('array[0] and [plain]')).toBe(false)
    expect(inlineSpans('array[0] and [plain]')).toEqual([
      { kind: 'text', text: 'array[0] and [plain]' }
    ])
    expect(inlineSpans('See [foo] and [bar](https://example.com)')).toEqual([
      { kind: 'text', text: 'See [foo] and ' },
      { kind: 'link', text: 'bar', href: 'https://example.com' }
    ])
  })

  it('supports angle-bracketed and space+paren destinations', () => {
    expect(inlineSpans('[doc](<file:///C:/Program Files (x86)/a (1).ts>)')).toEqual([
      { kind: 'link', text: 'doc', href: 'file:///C:/Program Files (x86)/a (1).ts' }
    ])
    expect(inlineSpans('[doc](file:///C:/Program Files (x86)/app.ts)')).toEqual([
      { kind: 'link', text: 'doc', href: 'file:///C:/Program Files (x86)/app.ts' }
    ])
  })
})
