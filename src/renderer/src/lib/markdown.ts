/**
 * The markdown a thread message is allowed to carry, parsed into blocks and inline runs.
 *
 * ⛔ **This replaces the rule that there was no markdown here, and the rule was right for what it
 * was written about.** `codeSpans` says every message in a task thread is written by this codebase
 * or typed by an operator, and that identifiers in backticks were the whole of what they contained.
 * That stopped being true when conversations arrived: an agent's reply is *its own prose*, written
 * by a CLI whose house style is markdown, and t369's thread rendered `**So the order is:**` and
 * `## Yes — macOS` as literal asterisks and hashes down the page (reported 2026-09-11). The reader
 * got the punctuation and none of the structure it encodes — the same failure the backticks had,
 * one layer up.
 *
 * ⛔ **A closed list of constructs, and no HTML, ever.** Agent output is untrusted text
 * (AGENTS.md: *the TUI is for humans, the transcript is for the machine*), so nothing here produces
 * markup from the message's own characters: there is no raw-HTML passthrough, no `dangerouslySet…`
 * anywhere downstream, and the only attribute any of this can reach is a link's `href` — which is
 * whitelisted to `http`, `https` and `mailto` here, at the parse, so a `javascript:` URL is not a
 * link at all and renders as the text it was written as.
 *
 * ⛔ **Nothing here reads state out of a message.** It decides how text is *drawn*. No caller may
 * branch on a block kind to decide what a run did — that is what the transcript and the typed
 * events are for.
 *
 * ⚠️ **Deliberately not CommonMark.** No nested block structure, no reference links, no setext
 * headings, no HTML entities. Pipe tables are the one GitHub extension kept (t908: t905's agent
 * wrote a nine-row table and the thread printed the pipes). Those are a parser's worth of edge cases in exchange for
 * constructs that do not appear in the output this exists to render; what is here is what an agent
 * CLI actually emits. A construct this does not know is left as the literal characters the agent
 * wrote, which is the same thing the whole thread did before and is never wrong, only plain.
 *
 * ⚠️ **Split from the rendering on purpose**, for the reason `codeSpans` gives: the parsing is what
 * can be wrong in an interesting way, and a pure function over strings is the only shape of that a
 * test can pin cheaply.
 */

/** One run of text inside a block, and what it is set as. */
export interface Inline {
  kind: 'text' | 'code' | 'strong' | 'em' | 'strike' | 'link' | 'artifact'
  text: string
  /** Only on `link`, and only ever an `http`, `https`, `mailto`, `file` or `vscode` URL. */
  href?: string
  /** Optional nested inline spans for formatted containers (`link`, `strong`, `em`, `strike`). */
  children?: Inline[]
  /** Only on `artifact`: the relative file path to view. */
  path?: string
}

export type Block =
  | { kind: 'heading'; level: number; spans: Inline[] }
  | { kind: 'paragraph'; spans: Inline[] }
  /** ⚠️ `text` is verbatim, including its newlines: a code fence is the one place they are data. */
  | { kind: 'code'; lang: string | null; text: string }
  | { kind: 'list'; ordered: boolean; start: number; items: Array<{ spans: Inline[]; depth: number }> }
  | { kind: 'quote'; spans: Inline[] }
  /** ⚠️ Every row has exactly `header.length` cells, padded or cut, so a renderer never counts. */
  | { kind: 'table'; align: TableAlign[]; header: Inline[][]; rows: Inline[][][] }
  | { kind: 'rule' }

export type TableAlign = 'left' | 'center' | 'right' | null

/** ⛔ The whole of what a link may point at. Everything else stays literal text. */
const SAFE_SCHEME = /^(https?:|mailto:|file:|vscode:)/i

/** Whether a path string names a safe relative markdown artifact inside the repository. */
export function isMarkdownFilePath(raw: string): boolean {
  const norm = raw.replace(/\\/g, '/').trim()
  if (!norm.toLowerCase().endsWith('.md')) return false
  if (norm.includes('://') || norm.startsWith('/') || /^[a-zA-Z]:/.test(norm)) return false
  const parts = norm.split('/')
  if (parts.some((p) => p === '..' || p === '')) return false
  if (parts[0] === '.git') return false
  return true
}

export function normalizeArtifactPath(raw: string): string {
  return raw.replace(/\\/g, '/').trim().replace(/^\.\//, '')
}

/**
 * ⚠️ **Order matters and the code span goes first.** Backticks are the strongest fence in this
 * grammar — `**` inside one is two asterisks, not emphasis — so the code alternative has to win the
 * match, which in a single regex means being written first.
 *
 * ⚠️ No newline inside any of them, for the reason `CODE_SPAN` gives in `codespans.ts`: a lone `*`
 * an operator typed would otherwise swallow every line up to the next one.
 */
const INLINE =
  /(`[^`\n]+`)|(\*\*[^\n]+?\*\*)|(~~[^\n]+?~~)|(\*[^\s*][^\n]*?\*|(?<![A-Za-z0-9_])_[^\s_](?:[^\n]*?[^\s_])?_(?![A-Za-z0-9_]))|(\[)|(https?:\/\/[^\s<>"'`]+)|\b([a-zA-Z0-9_.-]+(?:[/\\][a-zA-Z0-9_.-]+)*\.md)\b/gi

function pushText(out: Inline[], text: string): void {
  if (!text) return
  const prev = out[out.length - 1]
  if (prev && prev.kind === 'text') prev.text += text
  else out.push({ kind: 'text', text })
}

/**
 * Scan a markdown link `[label](destination)` starting at `[` in linear time without backtracking.
 * Returns `null` when no valid same-line link starts at `start`.
 */
function scanMarkdownLink(
  text: string,
  start: number,
  lineEnd: number
): { end: number; label: string; rawHref: string } | null {
  let i = start + 1
  while (i < lineEnd) {
    const ch = text[i]
    if (ch === '`') {
      const closeTick = text.indexOf('`', i + 1)
      if (closeTick !== -1 && closeTick < lineEnd) {
        i = closeTick + 1
        continue
      }
    } else if (ch === ']') {
      break
    }
    i += 1
  }
  if (i >= lineEnd || text[i] !== ']' || text[i + 1] !== '(') return null
  const label = text.slice(start + 1, i)
  const destStart = i + 2
  if (destStart >= lineEnd) return null

  if (text[destStart] === '<') {
    const gt = text.indexOf('>', destStart + 1)
    if (gt > destStart + 1 && gt < lineEnd && text[gt + 1] === ')') {
      return { end: gt + 2, label, rawHref: text.slice(destStart, gt + 1) }
    }
  }

  let depth = 0
  let firstClose = -1
  for (let k = destStart; k < lineEnd; k += 1) {
    const ch = text[k]
    if (ch === '(') {
      depth += 1
    } else if (ch === ')') {
      if (depth === 0) {
        if (k === destStart) return null
        return { end: k + 1, label, rawHref: text.slice(destStart, k) }
      }
      if (firstClose === -1) firstClose = k
      depth -= 1
    }
  }
  if (firstClose > destStart) {
    return { end: firstClose + 1, label, rawHref: text.slice(destStart, firstClose) }
  }
  return null
}

function pushFormatted(
  out: Inline[],
  kind: 'strong' | 'em' | 'strike',
  inner: string,
  withinLink: boolean
): void {
  const children = inlineSpans(inner, withinLink)
  const hasNested = children.some((c) => c.kind !== 'text')
  out.push({ kind, text: inner, ...(hasNested ? { children } : {}) })
}

/**
 * ⭐ **A bare URL is a link.** *"Pull request opened for `…` into `main`: https://github.com/…/pull/141"*
 * printed an address nobody could click (t401, 2026-09-12), and agents write bare URLs far more often
 * than `[text](url)`. ⚠️ Trailing sentence punctuation is not part of it — a URL at the end of a
 * sentence would otherwise open `…/pull/141.` — and a closing bracket is kept only when the URL
 * opened one, so `(see https://x/y)` does not swallow the parenthesis.
 */
function trimUrl(url: string): string {
  let out = url.replace(/[.,;:!?]+$/, '')
  while (out.endsWith(')') && (out.match(/\(/g)?.length ?? 0) < (out.match(/\)/g)?.length ?? 0)) {
    out = out.slice(0, -1).replace(/[.,;:!?]+$/, '')
  }
  return out
}

/**
 * Split one line's worth of text into its inline runs.
 *
 * ⛔ Total, like `codeSpans`: concatenating every `text` back, minus the fences, is the input. A
 * string with no markup in it returns one `text` run rather than an empty list.
 */
export function inlineSpans(text: string, withinLink = false): Inline[] {
  const out: Inline[] = []
  let pos = 0
  let noLinkBefore = -1
  while (pos < text.length) {
    // Reset immediately before exec because inlineSpans recurses for nested formatting and link labels.
    INLINE.lastIndex = pos
    const match = INLINE.exec(text)
    if (!match) break
    const idx = match.index
    if (idx > pos) pushText(out, text.slice(pos, idx))

    if (match[5]) {
      if (idx < noLinkBefore) {
        pushText(out, '[')
        pos = idx + 1
        continue
      }
      const nl = text.indexOf('\n', idx)
      const lineEnd = nl === -1 ? text.length : nl
      const openIdx = text.indexOf('](', idx + 1)
      if (openIdx === -1 || openIdx >= lineEnd) {
        noLinkBefore = lineEnd
        pushText(out, '[')
        pos = idx + 1
        continue
      }
      const closeIdx = text.indexOf(')', openIdx + 2)
      if (closeIdx === -1 || closeIdx >= lineEnd) {
        noLinkBefore = lineEnd
        pushText(out, '[')
        pos = idx + 1
        continue
      }
      const link = scanMarkdownLink(text, idx, lineEnd)
      if (!link) {
        pushText(out, '[')
        pos = idx + 1
        continue
      }
      const { label, rawHref } = link
      let href = rawHref.trim()
      if (href.startsWith('<') && href.endsWith('>')) {
        href = href.slice(1, -1).trim()
      }
      const titleMatch = /^(\S+)\s+(?:"[^"]*"|'[^']*')\s*$/.exec(href)
      if (titleMatch && titleMatch[1]) {
        href = titleMatch[1]
      }
      if (href.startsWith('file:')) {
        href = href.replace(/\\/g, '/')
      }
      // ⛔ Whitelisted at the parse, not at the render: a scheme this does not know never becomes an
      // `href`, so no component downstream has to remember to check one.
      if (!withinLink && SAFE_SCHEME.test(href)) {
        const linkText = label || href
        const children = label ? inlineSpans(label, true) : undefined
        const hasFormattedChildren = children && children.some((c) => c.kind !== 'text')
        out.push({
          kind: 'link',
          text: linkText,
          href,
          ...(hasFormattedChildren ? { children } : {})
        })
      } else if (!withinLink && isMarkdownFilePath(href)) {
        const cleanLabel =
          label.startsWith('`') && label.endsWith('`') && label.length >= 2 ? label.slice(1, -1) : label
        out.push({ kind: 'artifact', text: cleanLabel || href, path: normalizeArtifactPath(href) })
      } else {
        pushText(out, text.slice(idx, link.end))
      }
      pos = link.end
      continue
    }

    if (match[6]) {
      // ⚠️ Only `http`/`https` can reach this alternative, so the scheme whitelist below holds for it
      // by construction; the trim can shorten the token, and what it cut is left for the next pass.
      const token = trimUrl(match[0])
      if (withinLink) pushText(out, token)
      else out.push({ kind: 'link', text: token, href: token })
      pos = idx + token.length
      continue
    }

    if (match[7]) {
      const token = match[0]
      if (!withinLink && isMarkdownFilePath(token)) {
        out.push({ kind: 'artifact', text: token, path: normalizeArtifactPath(token) })
      } else {
        pushText(out, token)
      }
      pos = idx + token.length
      continue
    }

    const token = match[0]
    if (match[1]) {
      const inner = token.slice(1, -1)
      if (!withinLink && isMarkdownFilePath(inner)) {
        out.push({ kind: 'artifact', text: inner, path: normalizeArtifactPath(inner) })
      } else {
        out.push({ kind: 'code', text: inner })
      }
    } else if (match[2]) {
      pushFormatted(out, 'strong', token.slice(2, -2), withinLink)
    } else if (match[3]) {
      pushFormatted(out, 'strike', token.slice(2, -2), withinLink)
    } else {
      pushFormatted(out, 'em', token.slice(1, -1), withinLink)
    }
    pos = idx + token.length
  }
  if (pos < text.length) pushText(out, text.slice(pos))
  return out
}

const HEADING = /^(#{1,6})\s+(.*)$/
const FENCE = /^\s*(?:```|~~~)\s*([A-Za-z0-9_+-]*)\s*$/
const RULE = /^\s*(?:-{3,}|\*{3,}|_{3,})\s*$/
const BULLET = /^(\s*)[-*+]\s+(.*)$/
const NUMBERED = /^(\s*)(\d{1,9})[.)]\s+(.*)$/
const QUOTE = /^\s*>\s?(.*)$/

/**
 * Split one table row into its cells. A leading and a trailing pipe are decoration, and `\|` is a
 * literal pipe inside a cell (GitHub's rule — it splits even inside backticks, so an agent that
 * wants a pipe in a code span has to escape it, and does).
 */
function tableCells(line: string): string[] {
  let body = line.trim()
  if (body.startsWith('|')) body = body.slice(1)
  if (body.endsWith('|') && !body.endsWith('\\|')) body = body.slice(0, -1)
  const cells: string[] = []
  let cell = ''
  for (let i = 0; i < body.length; i += 1) {
    const ch = body[i] as string
    if (ch === '\\' && body[i + 1] === '|') {
      cell += '|'
      i += 1
    } else if (ch === '|') {
      cells.push(cell.trim())
      cell = ''
    } else {
      cell += ch
    }
  }
  cells.push(cell.trim())
  return cells
}

const TABLE_DELIMITER_CELL = /^:?-+:?$/

/**
 * The delimiter row's alignments, or null when the line is not one.
 *
 * ⚠️ It must hold a pipe, or `---` — a rule — would open a table under any line above it.
 */
function tableAlignments(line: string): TableAlign[] | null {
  if (!line.includes('|')) return null
  const cells = tableCells(line)
  if (!cells.every((cell) => TABLE_DELIMITER_CELL.test(cell))) return null
  return cells.map((cell) => {
    const left = cell.startsWith(':')
    const right = cell.endsWith(':')
    return left && right ? 'center' : right ? 'right' : left ? 'left' : null
  })
}

/** How far a list item may be indented before the indentation stops meaning anything. */
const MAX_DEPTH = 3

function depthOf(indent: string): number {
  return Math.min(MAX_DEPTH, Math.floor(indent.replace(/\t/g, '  ').length / 2))
}

/**
 * Parse a whole message into blocks.
 *
 * ⛔ **A fence is opened by its own line and closed by the next one, and nothing inside it is
 * parsed.** An unterminated fence runs to the end of the message rather than failing: an agent's
 * reply can be truncated mid-block, and the honest rendering of half a code block is half a code
 * block, not a page of text set as prose.
 *
 * ⚠️ **Line breaks inside a paragraph are kept**, which CommonMark would fold away. This is a chat
 * transcript: an agent that wrote three short lines meant three lines, and joining them is a change
 * to what it said. The renderer sets paragraphs `pre-wrap` to match.
 */
export function markdownBlocks(text: string): Block[] {
  const lines = text.replace(/\r\n?/g, '\n').split('\n')
  const blocks: Block[] = []
  let para: string[] = []
  let quote: string[] = []

  const flushParagraph = (): void => {
    if (para.length === 0) return
    blocks.push({ kind: 'paragraph', spans: inlineSpans(para.join('\n')) })
    para = []
  }
  const flushQuote = (): void => {
    if (quote.length === 0) return
    blocks.push({ kind: 'quote', spans: inlineSpans(quote.join('\n')) })
    quote = []
  }
  const flush = (): void => {
    flushParagraph()
    flushQuote()
  }

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i] as string
    const fence = FENCE.exec(line)
    if (fence) {
      flush()
      const body: string[] = []
      i += 1
      while (i < lines.length && !FENCE.test(lines[i] as string)) {
        body.push(lines[i] as string)
        i += 1
      }
      blocks.push({ kind: 'code', lang: fence[1] || null, text: body.join('\n') })
      continue
    }

    if (line.trim() === '') {
      flush()
      continue
    }

    const quoted = QUOTE.exec(line)
    if (quoted) {
      flushParagraph()
      quote.push(quoted[1] as string)
      continue
    }
    flushQuote()

    // ⛔ A table is a header line *and* a delimiter row under it with the same number of cells.
    // A line with a pipe in it and nothing beneath is prose, which is what it was before.
    // ⚠️ Rows run until a blank line or one with no pipe, and a table may interrupt a paragraph.
    if (line.includes('|') && i + 1 < lines.length) {
      const align = tableAlignments(lines[i + 1] as string)
      const header = tableCells(line)
      if (align && align.length === header.length) {
        flush()
        const rows: Inline[][][] = []
        i += 2
        while (i < lines.length && (lines[i] as string).trim() !== '' && (lines[i] as string).includes('|')) {
          const cells = tableCells(lines[i] as string)
          rows.push(header.map((_, c) => inlineSpans(cells[c] ?? '')))
          i += 1
        }
        i -= 1
        blocks.push({ kind: 'table', align, header: header.map((cell) => inlineSpans(cell)), rows })
        continue
      }
    }

    // ⚠️ Ahead of the bullet, because `---` matches `[-*+]\s+` the moment somebody writes `- - -`
    // and a rule set as a one-item list is the wrong reading of an unambiguous line.
    if (RULE.test(line)) {
      flush()
      blocks.push({ kind: 'rule' })
      continue
    }

    const heading = HEADING.exec(line)
    if (heading) {
      flush()
      blocks.push({
        kind: 'heading',
        level: (heading[1] as string).length,
        spans: inlineSpans(heading[2] as string)
      })
      continue
    }

    const bullet = BULLET.exec(line)
    const numbered = NUMBERED.exec(line)
    if (bullet || numbered) {
      flushParagraph()
      const ordered = !bullet
      const indent = (bullet ? bullet[1] : numbered?.[1]) as string
      const body = (bullet ? bullet[2] : numbered?.[3]) as string
      const last = blocks[blocks.length - 1]
      // ⚠️ Runs of the same kind join into one list; a bullet run interrupted by an ordered one
      // starts a second list, because they are two lists and numbering one from the other's start
      // would print numbers nobody wrote.
      if (last && last.kind === 'list' && last.ordered === ordered) {
        last.items.push({ spans: inlineSpans(body), depth: depthOf(indent) })
      } else {
        blocks.push({
          kind: 'list',
          ordered,
          start: ordered ? Number.parseInt(numbered?.[2] ?? '1', 10) : 1,
          items: [{ spans: inlineSpans(body), depth: depthOf(indent) }]
        })
      }
      continue
    }

    para.push(line)
  }
  flush()
  return blocks
}

/**
 * Is there anything in this text a markdown reading would change?
 *
 * ⚠️ For the one caller that needs to ask rather than render: a message of plain prose parses to a
 * single paragraph of a single `text` run, and is identical either way.
 */
export function hasMarkdown(text: string): boolean {
  const blocks = markdownBlocks(text)
  if (blocks.length !== 1) return true
  const only = blocks[0]
  if (!only || only.kind !== 'paragraph') return true
  return only.spans.length !== 1 || only.spans[0]?.kind !== 'text'
}
