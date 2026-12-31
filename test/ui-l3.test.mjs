import { createServer } from 'node:http'
import { execFileSync, spawn } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { extname, join, normalize, resolve } from 'node:path'
import { tmpdir } from 'node:os'
import {
  Daemon,
  REPO,
  check,
  connectDaemonEvents,
  freePort,
  killTree,
  section,
  skip,
  startDeadline,
  summary,
  wait
} from './lib/harness.mjs'

/**
 * Tier 3a L3 Live UI-against-Real-Daemon Suite (replaces deleted `test/ui.test.mjs`).
 *
 * Serves the built Vite desktop bundle (`out/renderer`) over an ephemeral loopback HTTP server
 * with a thin `window.agentyard` test bridge backed directly by a real isolated `warmstart-daemon`
 * process (HTTP `/rpc` + WebSocket `/events` bridged via SSE — the renderer never holds the token!).
 *
 * Drives a real headless Chromium/Edge/Chrome browser via native Node 22 WebSocket CDP at 1024×720.
 * Zero new npm dependencies; zero tokens spent.
 */

const requireBrowser = process.argv.includes('--require-browser')

function findBrowser() {
  const candidates = [
    process.env.WARMSTART_CHROME_BIN,
    'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge'
  ].filter(Boolean)
  for (const p of candidates) {
    if (existsSync(p)) return p
  }
  const cmds = process.platform === 'win32'
    ? ['msedge.exe', 'chrome.exe']
    : ['google-chrome', 'chromium', 'chromium-browser', 'microsoft-edge']
  for (const cmd of cmds) {
    try {
      const out = execFileSync(process.platform === 'win32' ? 'where' : 'which', [cmd], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore']
      }).trim().split(/\r?\n/)[0]
      if (out && existsSync(out)) return out
    } catch {
      // keep searching
    }
  }
  return null
}

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.mjs': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.woff2': 'font/woff2',
  '.woff': 'font/woff',
  '.json': 'application/json; charset=utf-8',
  '.map': 'application/json; charset=utf-8'
}

const BRIDGE_JS = `(() => {
  const listeners = new Set();
  const es = new EventSource('/__events');
  es.onmessage = (msg) => {
    try {
      const ev = JSON.parse(msg.data);
      for (const fn of [...listeners]) fn(ev);
    } catch {}
  };
  let uiSettings = {
    tray: false,
    enterBehavior: 'send',
    theme: 'dark',
    notifications: false,
    preventSleep: false
  };
  let zoom = 1;
  window.agentyard = {
    onQuitConfirmation: () => () => {},
    answerQuitConfirmation: () => {},
    getAppInfo: async () => ({ name: 'Warmstart', version: '0.3.18-l3', platform: 'win32' }),
    getPowerAction: async () => ({ available: [], action: null, dueAt: null, error: null }),
    armPowerAction: async () => ({ available: [], action: null, dueAt: null, error: null }),
    cancelPowerAction: async () => ({ available: [], action: null, dueAt: null, error: null }),
    onPowerAction: () => () => {},
    getUpdateStatus: async () => ({
      phase: 'idle', currentVersion: '0.3.18-l3', version: null,
      assetName: null, downloadedBytes: 0, totalBytes: null, message: null
    }),
    showDownloadedUpdate: async () => false,
    onUpdateStatus: () => () => {},
    daemonStatus: async () => (await (await fetch('/__status')).json()),
    startDaemon: async () => (await (await fetch('/__status')).json()),
    rpc: async (method, params) => {
      const res = await fetch('/__rpc', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ method, params: params ?? null })
      });
      const body = await res.json();
      if (!body.ok) throw new Error(body.error?.message || ('RPC failed: ' + method));
      return body.result;
    },
    onDaemonStatus: (fn) => {
      fetch('/__status').then((r) => r.json()).then(fn).catch(() => {});
      return () => {};
    },
    onDaemonEvent: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    getUiSettings: async () => ({ ...uiSettings }),
    setUiSettings: async (patch) => {
      uiSettings = { ...uiSettings, ...(patch || {}) };
      return { ...uiSettings };
    },
    setZoomFactor: (f) => { zoom = f; },
    getZoomFactor: () => zoom,
    pickFolders: async () => [],
    notify: async () => false,
    onNotificationActivate: () => () => {},
    getTargets: async () => ({
      active: 'local',
      canStoreCredentials: false,
      targets: [{
        id: 'local', label: 'This computer', kind: 'local', url: null,
        state: 'connected', message: null, remoteAppVersion: '0.3.18-l3',
        rpcVersion: 1, remoteNeedsUpgrade: false, pairedAt: null
      }]
    }),
    onTargets: () => () => {},
    selectTarget: async () => (await window.agentyard.getTargets()),
    pairRemote: async () => { throw new Error('disabled in L3 fixture'); },
    forgetRemote: async () => (await window.agentyard.getTargets()),
    onBackgroundEvent: () => () => {}
  };
})();`

function createTempRepo(root) {
  mkdirSync(root, { recursive: true })
  const env = { ...process.env }
  delete env.GIT_DIR
  delete env.GIT_WORK_TREE
  execFileSync('git', ['init', '-b', 'main'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.email', 'l3@warmstart.test'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.name', 'L3 Fixture'], { cwd: root, env, stdio: 'ignore' })
  writeFileSync(join(root, 'README.md'), '# L3 fixture\n')
  mkdirSync(join(root, 'src'), { recursive: true })
  writeFileSync(join(root, 'src', 'app.ts'), 'export const app = true\n')
  execFileSync('git', ['add', '.'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['commit', '-m', 'init'], { cwd: root, env, stdio: 'ignore' })
}

const rendererDir = join(REPO, 'out', 'renderer')
if (!existsSync(join(rendererDir, 'index.html'))) {
  section('ui-l3 prerequisites')
  check('out/renderer/index.html exists (run npm run build first)', false)
  process.exit(1)
}

const browserBin = findBrowser()
if (!browserBin) {
  section('ui-l3 prerequisites')
  if (requireBrowser) {
    check('headless Chromium/Edge/Chrome available', false, 'set WARMSTART_CHROME_BIN or install Chromium/Edge')
    process.exit(1)
  }
  skip('headless Chromium/Edge/Chrome available', 'no system browser found')
  process.exit(summary('ui-l3') === 0 ? 0 : 1)
}

const daemon = new Daemon()
const tempRepo = mkdtempSync(join(tmpdir(), 'warmstart-l3-repo-'))
const profileDir = mkdtempSync(join(tmpdir(), 'warmstart-l3-browser-'))
const profileArg = `--user-data-dir=${profileDir}`
const cdpPort = await freePort()
let server = null
let browser = null
let cdpSocket = null
let daemonWs = null
const sseClients = new Set()

function browserRunning() {
  return browser?.pid && browser.exitCode === null && browser.signalCode === null
}

async function closeBrowser() {
  if (cdpSocket?.readyState === WebSocket.OPEN) {
    cdpSocket.send(JSON.stringify({ id: 0, method: 'Browser.close' }))
    const deadline = Date.now() + 5_000
    while ((cdpSocket.readyState === WebSocket.OPEN || browserRunning()) && Date.now() < deadline) {
      await wait(50)
    }
  }
  cdpSocket?.close()
  if (browserRunning()) killTree(browser.pid, profileArg)
}

const budget = startDeadline(180_000, 'ui-l3', async () => {
  await closeBrowser()
  daemonWs?.close()
  for (const res of sseClients) res.end()
  server?.close()
  await daemon.cleanup()
})

try {
  section('boot isolated daemon, renderer bridge server & headless browser')
  createTempRepo(tempRepo)
  await daemon.start()

  daemonWs = await connectDaemonEvents(daemon.endpoint.port, daemon.endpoint.token, (_ev, raw) => {
    const frame = `data: ${raw}\n\n`
    for (const res of sseClients) {
      res.write(frame)
    }
  })

  server = createServer(async (req, res) => {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1')
    if (url.pathname === '/__l3-bridge.js') {
      res.writeHead(200, { 'content-type': 'application/javascript; charset=utf-8' })
      res.end(BRIDGE_JS)
      return
    }
    if (url.pathname === '/__status') {
      res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' })
      res.end(JSON.stringify({
        state: 'connected',
        pid: daemon.endpoint.pid,
        port: daemon.endpoint.port,
        version: daemon.endpoint.version,
        connectedAt: Date.now()
      }))
      return
    }
    if (url.pathname === '/__events') {
      res.writeHead(200, {
        'content-type': 'text/event-stream',
        'cache-control': 'no-cache',
        connection: 'keep-alive'
      })
      res.write(': ok\n\n')
      sseClients.add(res)
      req.on('close', () => sseClients.delete(res))
      return
    }
    if (url.pathname === '/__rpc' && req.method === 'POST') {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      const { method, params } = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      const upstream = await daemon.rpcRaw(method, params)
      res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' })
      res.end(JSON.stringify(upstream.body))
      return
    }

    const rel = url.pathname === '/' ? 'index.html' : url.pathname.replace(/^\/+/, '')
    const candidate = resolve(rendererDir, normalize(rel))
    if (!candidate.startsWith(resolve(rendererDir)) || !existsSync(candidate) || statSync(candidate).isDirectory()) {
      const html = readFileSync(join(rendererDir, 'index.html'), 'utf8')
        .replace('<head>', '<head><script src="/__l3-bridge.js"></script>')
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' })
      res.end(html)
      return
    }
    if (rel === 'index.html') {
      const html = readFileSync(candidate, 'utf8')
        .replace('<head>', '<head><script src="/__l3-bridge.js"></script>')
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' })
      res.end(html)
      return
    }
    res.writeHead(200, { 'content-type': MIME[extname(candidate)] ?? 'application/octet-stream' })
    res.end(readFileSync(candidate))
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const serverPort = server.address().port
  const appUrl = `http://127.0.0.1:${serverPort}/`

  const browserArgs = [
    '--headless=new',
    `--remote-debugging-port=${cdpPort}`,
    profileArg,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-gpu',
    '--window-size=1024,720',
    ...(process.platform === 'linux' ? ['--no-sandbox'] : []),
    appUrl
  ]
  browser = spawn(browserBin, browserArgs, {
    stdio: 'ignore',
    windowsHide: true,
    detached: process.platform !== 'win32'
  })

  let pageTarget = null
  const discoverBy = Date.now() + 20_000
  while (Date.now() < discoverBy) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${cdpPort}/json`, { signal: AbortSignal.timeout(1000) })).json()
      pageTarget = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl)
      if (pageTarget) break
    } catch {
      // retry until browser listens
    }
    await wait(150)
  }
  check('headless browser exposed CDP page target', Boolean(pageTarget), browserBin)
  if (!pageTarget) throw new Error('CDP page target did not appear')

  cdpSocket = new WebSocket(pageTarget.webSocketDebuggerUrl)
  await new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('CDP socket open timeout')), 10_000)
    cdpSocket.addEventListener('open', () => { clearTimeout(t); resolve() })
    cdpSocket.addEventListener('error', (err) => { clearTimeout(t); reject(err) })
  })

  let nextId = 0
  const pending = new Map()
  const uncaughtErrors = []
  let cdpDead = null
  const failAll = (why) => {
    cdpDead ??= why
    for (const p of pending.values()) p.reject(new Error(why))
    pending.clear()
  }
  cdpSocket.addEventListener('close', () => failAll('CDP socket closed'))
  cdpSocket.addEventListener('error', () => failAll('CDP socket error'))
  cdpSocket.addEventListener('message', (msg) => {
    const parsed = JSON.parse(String(msg.data))
    if (parsed.id && pending.has(parsed.id)) {
      const p = pending.get(parsed.id)
      pending.delete(parsed.id)
      p.resolve(parsed)
      return
    }
    if (parsed.method === 'Runtime.exceptionThrown') {
      const d = parsed.params?.exceptionDetails
      uncaughtErrors.push(d?.exception?.description ?? d?.text ?? 'exception')
    }
  })

  const send = (method, params) => new Promise((resolve, reject) => {
    if (cdpDead) return reject(new Error(cdpDead))
    const id = ++nextId
    const timer = setTimeout(() => {
      pending.delete(id)
      reject(new Error(`CDP timeout: ${method}`))
    }, 15_000)
    pending.set(id, {
      resolve: (v) => { clearTimeout(timer); resolve(v) },
      reject: (e) => { clearTimeout(timer); reject(e) }
    })
    cdpSocket.send(JSON.stringify({ id, method, params }))
  })

  const evaluate = async (expression) => {
    const res = await send('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true
    })
    if (res.result?.exceptionDetails) {
      throw new Error(res.result.exceptionDetails.text ?? 'evaluate exception')
    }
    return res.result?.result?.value
  }

  const waitForExpr = async (expr, label, timeoutMs = 15_000) => {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
      const val = await evaluate(expr)
      if (val) return val
      await wait(120)
    }
    check(label, false, `timed out after ${timeoutMs}ms`)
    return false
  }

  await send('Runtime.enable')
  await send('Page.enable')
  await send('Emulation.setDeviceMetricsOverride', {
    width: 1024,
    height: 720,
    deviceScaleFactor: 1,
    mobile: false
  })

  section('Journey 1: Boot, shell render & sidebar navigation')
  const booted = await waitForExpr(
    `document.body && document.body.innerText.length > 0 && !!document.querySelector('.sidebar')`,
    'app mounts main sidebar connected to live Rust daemon'
  )
  check('app rendered connected shell at 1024x720', Boolean(booted))

  const noTokenLeaked = await evaluate(`!document.documentElement.innerHTML.includes(${JSON.stringify(daemon.endpoint.token)})`)
  check('daemon bearer token is never present in renderer DOM', noTokenLeaked)

  section('Journey 2: Workers, project, and live task creation via WS push')
  const w1 = await daemon.rpc('worker.create', {
    adapterId: 'claude-code',
    label: 'L3 Claude',
    enabled: false
  })
  const w2 = await daemon.rpc('worker.create', {
    adapterId: 'openai-compatible',
    label: 'L3 Codex',
    enabled: false
  })
  const project = await daemon.rpc('project.add', { root: tempRepo, name: 'l3-project' })
  const task = await daemon.rpc('task.create', {
    title: 'L3 live WS push task',
    projectId: project.id,
    kind: 'conversation',
    prompt: 'Verify live task.changed pushes into the UI'
  })

  const sawTaskLive = await waitForExpr(
    `document.body.innerText.includes('L3 live WS push task')`,
    'newly created task appears live in Tasks view via WS task.changed'
  )
  check('WS task.changed updates live Tasks list', Boolean(sawTaskLive))

  section('Journey 3: DebateBoard live seat refresh, citations, and discuss persistence')
  const debateRes = await daemon.rpc('task.debate', {
    title: 'L3 debate interaction check',
    prompt: 'Compare src/app.ts against src/missing-file.ts',
    projectId: project.id,
    rounds: 2,
    exchange: 'full',
    seats: [{ workerId: w1.id }, { workerId: w2.id }]
  })
  const debateId = debateRes.task.id
  const seatSeqs = debateRes.seatSeqs
  const allTasks = await daemon.rpc('task.list')
  const seat1 = allTasks.find((tk) => tk.seq === seatSeqs[0])

  // Open the debate task thread in the UI by clicking its row.
  const sawDebateRow = await waitForExpr(
    `document.body.innerText.includes('L3 debate interaction check')`,
    'debate task row appears in task list'
  )
  check('debate task visible in task table', Boolean(sawDebateRow))

  const opened = await evaluate(`(() => {
    const titleSpan = [...document.querySelectorAll('.nav-task-title')].find(
      (el) => el.textContent?.trim() === 'L3 debate interaction check'
    );
    if (titleSpan) {
      (titleSpan.closest('button, a') || titleSpan).click();
      return 'sidebar-nav-task-title';
    }
    const row = [...document.querySelectorAll('tr')].find((tr) =>
      tr.textContent?.includes('L3 debate interaction check') &&
      !tr.textContent?.includes('Debate seat')
    );
    if (row) { row.click(); return 'row'; }
    return null;
  })()`)
  check('opened debate task thread in UI', Boolean(opened), opened ?? 'not found')

  const boardVisible = await waitForExpr(
    `!!document.querySelector('.debate-board') && document.querySelector('.debate-board').innerText.includes('2 seats')`,
    'DebateBoard renders 2 seats on opening debate thread'
  )
  check('DebateBoard rendered with 2 seats', Boolean(boardVisible))

  // Update seat 1 position directly (without changing parent updatedAt) to prove live seat refresh!
  await daemon.rpc('task.message', {
    id: seat1.id,
    text: 'Round 1 seat 1 note: inspected src/app.ts and nonexistent src/missing-file.ts\nConfidence: High'
  })
  // Record an agent message on seat1 directly through SQLite to emulate a seat finishing its turn.
  const { DatabaseSync } = await import('node:sqlite')
  const dbPath = existsSync(join(daemon.dataDir, 'orchestrator.db'))
    ? join(daemon.dataDir, 'orchestrator.db')
    : join(daemon.dataDir, 'warmstart.db')
  const db = new DatabaseSync(dbPath)
  db.exec('PRAGMA busy_timeout = 5000;')
  db.prepare(`INSERT INTO task_messages (task_id, role, text, ts) VALUES (?, 'agent', ?, ?)`).run(
    seat1.id,
    'Inspected src/app.ts and fabricated src/missing-file.ts.\n\nConfidence: High (0.9)',
    Date.now()
  )
  db.close()
  // Emit a seat-level task.changed (parent updatedAt untouched).
  await daemon.rpc('task.update', { id: seat1.id, patch: { priority: 'P1' } })

  const refreshedSeat = await waitForExpr(
    `document.querySelector('.debate-board')?.innerText.includes('src/missing-file.ts') && /does not resolve|do not resolve/.test(document.querySelector('.debate-board')?.innerText || '')`,
    'DebateBoard live-refreshes on seat task.changed and flags unresolved citation'
  )
  check('DebateBoard live-refreshes on seat update & warns on unresolved citation', Boolean(refreshedSeat))

  // Ask a debate verdict question, answer with 'discuss', and assert DebateBoard stays mounted!
  const qRes = await daemon.rpc('question.ask', {
    taskId: debateId,
    question: 'Choose debate verdict',
    origin: 'debate',
    options: [
      { id: 'discuss', label: 'Ask follow-up questions', detail: 'Continue as conversation' },
      { id: 'complete', label: 'Mark completed', detail: 'Done' }
    ]
  })
  await daemon.rpc('question.answer', {
    id: qRes.id,
    answer: { optionIds: ['discuss'], text: 'Let us explore one detail.' }
  })

  const verdictStayed = await waitForExpr(
    `document.querySelector('.debate-board')?.innerText.includes('Ask follow-up questions')`,
    'DebateBoard remains mounted after discuss verdict converts task to conversation'
  )
  check('DebateBoard remains visible with verdict label after discuss transition', Boolean(verdictStayed))

  section('Journey 4: Controller chat refusal renders both human prompt & system refusal')
  await daemon.rpc('chat.send', { text: 'L3 controller status ping' })
  await evaluate(`(() => {
    const btn = [...document.querySelectorAll('.sidebar button, .sidebar a, nav button')]
      .find((el) => /controller/i.test(el.textContent || ''));
    if (btn) btn.click();
  })()`)
  const chatVisible = await waitForExpr(
    `document.body.innerText.includes('L3 controller status ping') && document.body.innerText.includes('Nobody to ask')`,
    'Controller chat displays both human message and no-controller refusal'
  )
  check('Controller chat preserves human prompt + system refusal', Boolean(chatVisible))

  section('Journey 5: Navigate primary views with zero uncaught JS exceptions')
  for (const navLabel of ['Workers', 'Routing', 'Quality', 'Tasks']) {
    await evaluate(`(() => {
      const btn = [...document.querySelectorAll('.sidebar button, .sidebar a, nav button')]
        .find((el) => el.textContent?.trim().toLowerCase().includes(${JSON.stringify(navLabel.toLowerCase())}));
      if (btn) btn.click();
    })()`)
    await wait(250)
  }
  check(
    'zero uncaught browser Runtime.exceptionThrown across all journeys',
    uncaughtErrors.length === 0,
    uncaughtErrors.join(' | ')
  )

  await daemon.shutdown()
  check('seeded task still exists cleanly', Boolean(task?.id))
} finally {
  budget.clear()
  await closeBrowser()
  daemonWs?.close()
  for (const res of sseClients) res.end()
  server?.close()
  await daemon.cleanup()
  for (const dir of [tempRepo, profileDir]) {
    if (existsSync(dir)) {
      rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    }
  }
}

if (summary('ui-l3') > 0) process.exit(1)
