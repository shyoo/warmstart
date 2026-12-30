import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import ts from 'typescript'
import {
  Daemon,
  REPO,
  check,
  connectDaemonEvents,
  section,
  startDeadline,
  summary,
  wait
} from './lib/harness.mjs'

/**
 * Runtime wire-contract test against the real `warmstart-daemon` binary.
 *
 * Uses the already-installed TypeScript Compiler API (`typescript` 5.9) to inspect
 * `RpcMap` and `DaemonEvent` in `src/shared/protocol.ts`, then validates actual HTTP `/rpc`
 * responses and live WebSocket `/events` payloads produced by a seeded daemon.
 *
 * Catches missing required fields, wrong casing (`snake_case` leaking into `camelCase`),
 * wrong primitive types, and bad nullability that `status !== 404` sweeps cannot see.
 */

function createProtocolChecker() {
  const configPath = join(REPO, 'tsconfig.web.json')
  const configFile = ts.readConfigFile(configPath, ts.sys.readFile)
  if (configFile.error) {
    throw new Error(ts.flattenDiagnosticMessageText(configFile.error.messageText, '\n'))
  }
  const parsed = ts.parseJsonConfigFileContent(configFile.config, ts.sys, REPO)
  const protocolPath = join(REPO, 'src', 'shared', 'protocol.ts').replaceAll('\\', '/')
  const program = ts.createProgram({
    rootNames: [protocolPath],
    options: { ...parsed.options, noEmit: true }
  })
  const checker = program.getTypeChecker()
  const source = program.getSourceFile(protocolPath)
  if (!source) throw new Error(`Could not load ${protocolPath}`)

  let rpcMapNode = null
  let daemonEventNode = null
  ts.forEachChild(source, (node) => {
    if (ts.isInterfaceDeclaration(node) && node.name.text === 'RpcMap') {
      rpcMapNode = node
    }
    if (ts.isTypeAliasDeclaration(node) && node.name.text === 'DaemonEvent') {
      daemonEventNode = node
    }
  })
  if (!rpcMapNode) throw new Error('Could not locate interface RpcMap')
  if (!daemonEventNode) throw new Error('Could not locate type DaemonEvent')

  const rpcMapType = checker.getTypeAtLocation(rpcMapNode)
  const daemonEventType = checker.getTypeAtLocation(daemonEventNode)

  const rpcResultTypes = new Map()
  for (const prop of checker.getPropertiesOfType(rpcMapType)) {
    const propType = checker.getTypeOfSymbolAtLocation(prop, rpcMapNode)
    const resultProp = checker.getPropertyOfType(propType, 'result')
    if (resultProp) {
      rpcResultTypes.set(prop.getName(), checker.getTypeOfSymbolAtLocation(resultProp, rpcMapNode))
    }
  }

  return { checker, rpcResultTypes, daemonEventType, rpcMapNode }
}

function describeValue(value) {
  if (value === null) return 'null'
  if (value === undefined) return 'undefined'
  if (Array.isArray(value)) return `Array(${value.length})`
  if (typeof value === 'object') {
    const keys = Object.keys(value)
    return `{${keys.slice(0, 6).join(', ')}${keys.length > 6 ? ', …' : ''}}`
  }
  return JSON.stringify(value)
}

function isObjectLike(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function validateType(checker, type, value, path, errors, depth = 0, seen = new Set()) {
  if (depth > 10) return true
  if (!type) return true

  const flags = type.getFlags()
  if (flags & (ts.TypeFlags.Any | ts.TypeFlags.Unknown)) return true
  if (flags & (ts.TypeFlags.Void | ts.TypeFlags.Undefined)) {
    if (value === undefined || value === null) return true
    errors.push(`${path}: expected void/undefined, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.Null) {
    if (value === null) return true
    errors.push(`${path}: expected null, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.Never) {
    errors.push(`${path}: expected never, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.StringLiteral) {
    if (value === type.value) return true
    errors.push(`${path}: expected literal ${JSON.stringify(type.value)}, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.NumberLiteral) {
    if (value === type.value) return true
    errors.push(`${path}: expected literal ${JSON.stringify(type.value)}, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.BooleanLiteral) {
    const lit = checker.typeToString(type) === 'true'
    if (value === lit) return true
    errors.push(`${path}: expected literal ${lit}, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.String) {
    if (typeof value === 'string') return true
    errors.push(`${path}: expected string, got ${describeValue(value)}`)
    return false
  }
  if (flags & ts.TypeFlags.Number) {
    if (typeof value === 'number' && Number.isFinite(value)) return true
    errors.push(`${path}: expected number, got ${describeValue(value)}`)
    return false
  }
  if (flags & (ts.TypeFlags.Boolean | ts.TypeFlags.BooleanLike)) {
    if (typeof value === 'boolean') return true
    errors.push(`${path}: expected boolean, got ${describeValue(value)}`)
    return false
  }

  if (type.isUnion()) {
    // Discriminated union shortcut on `type` field for crisp errors on DaemonEvent, etc.
    if (isObjectLike(value) && typeof value.type === 'string') {
      const matching = type.types.filter((branch) => {
        const typeProp = checker.getPropertyOfType(branch, 'type')
        if (!typeProp) return false
        const t = checker.getTypeOfSymbolAtLocation(typeProp, branch.symbol?.valueDeclaration ?? typeProp.declarations?.[0])
        return t.isStringLiteral() && t.value === value.type
      })
      if (matching.length === 1) {
        return validateType(checker, matching[0], value, path, errors, depth + 1, seen)
      }
    }
    const branchErrors = []
    for (const branch of type.types) {
      const local = []
      if (validateType(checker, branch, value, path, local, depth + 1, seen)) {
        return true
      }
      branchErrors.push(local[0] ?? `${path}: did not match ${checker.typeToString(branch)}`)
    }
    errors.push(`${path}: value ${describeValue(value)} did not match union ${checker.typeToString(type)} (${branchErrors[0]})`)
    return false
  }

  if (type.isIntersection()) {
    let ok = true
    for (const part of type.types) {
      if (!validateType(checker, part, value, path, errors, depth + 1, seen)) {
        ok = false
      }
    }
    return ok
  }

  if (checker.isTupleType(type)) {
    if (!Array.isArray(value)) {
      errors.push(`${path}: expected tuple ${checker.typeToString(type)}, got ${describeValue(value)}`)
      return false
    }
    const refs = checker.getTypeArguments(type)
    let ok = true
    for (let i = 0; i < refs.length; i++) {
      if (!validateType(checker, refs[i], value[i], `${path}[${i}]`, errors, depth + 1, seen)) {
        ok = false
      }
    }
    return ok
  }

  if (checker.isArrayType(type)) {
    if (!Array.isArray(value)) {
      errors.push(`${path}: expected array ${checker.typeToString(type)}, got ${describeValue(value)}`)
      return false
    }
    const elemType = checker.getTypeArguments(type)[0]
    if (!elemType) return true
    let ok = true
    const sampleCount = Math.min(value.length, 5)
    for (let i = 0; i < sampleCount; i++) {
      if (!validateType(checker, elemType, value[i], `${path}[${i}]`, errors, depth + 1, seen)) {
        ok = false
      }
    }
    return ok
  }

  // Object / interface / Record type.
  const props = checker.getPropertiesOfType(type)
  const stringIndex = checker.getIndexTypeOfType(type, ts.IndexKind.String)
  if (props.length > 0 || stringIndex) {
    if (!isObjectLike(value)) {
      errors.push(`${path}: expected object ${checker.typeToString(type)}, got ${describeValue(value)}`)
      return false
    }
    const visitKey = `${type.id}:${path}`
    if (seen.has(visitKey)) return true
    const nextSeen = new Set(seen)
    nextSeen.add(visitKey)

    let ok = true
    for (const prop of props) {
      const name = prop.getName()
      const decl = prop.valueDeclaration ?? prop.declarations?.[0]
      const propType = decl ? checker.getTypeOfSymbolAtLocation(prop, decl) : checker.getAnyType()
      const optional = (prop.getFlags() & ts.SymbolFlags.Optional) !== 0
      const present = Object.prototype.hasOwnProperty.call(value, name)
      const val = value[name]
      if (!present || val === undefined) {
        if (optional) continue
        // Allow explicit union containing undefined to pass if key omitted.
        if (propType.isUnion() && propType.types.some((t) => t.getFlags() & ts.TypeFlags.Undefined)) {
          continue
        }
        errors.push(`${path}.${name}: missing required field (expected ${checker.typeToString(propType)})`)
        ok = false
        continue
      }
      if (!validateType(checker, propType, val, `${path}.${name}`, errors, depth + 1, nextSeen)) {
        ok = false
      }
    }
    if (stringIndex && props.length === 0) {
      for (const [k, v] of Object.entries(value).slice(0, 8)) {
        if (!validateType(checker, stringIndex, v, `${path}[${JSON.stringify(k)}]`, errors, depth + 1, nextSeen)) {
          ok = false
        }
      }
    }
    return ok
  }

  return true
}

function createTempGitRepo(root) {
  mkdirSync(root, { recursive: true })
  const env = { ...process.env }
  delete env.GIT_DIR
  delete env.GIT_WORK_TREE
  execFileSync('git', ['init', '-b', 'main'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.email', 'contract@warmstart.test'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.name', 'Contract Test'], { cwd: root, env, stdio: 'ignore' })
  writeFileSync(join(root, 'README.md'), '# Contract fixture\n')
  execFileSync('git', ['add', 'README.md'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['commit', '-m', 'init'], { cwd: root, env, stdio: 'ignore' })
}

const { checker, rpcResultTypes, daemonEventType } = createProtocolChecker()
const daemon = new Daemon()
const tempRepo = mkdtempSync(join(tmpdir(), 'warmstart-contract-repo-'))
let ws = null
const receivedEvents = []
const budget = startDeadline(120_000, 'rpc-contract', () => {
  ws?.close()
  return daemon.cleanup()
})

let validatedCalls = 0
const mismatches = []

async function callAndValidate(method, params) {
  const expectedType = rpcResultTypes.get(method)
  if (!expectedType) {
    check(`${method} exists in RpcMap`, false, 'not found in RpcMap')
    mismatches.push(`${method}: not found in RpcMap`)
    return null
  }
  let result
  try {
    result = await daemon.rpc(method, params)
  } catch (err) {
    check(`${method} RPC succeeded`, false, err instanceof Error ? err.message : String(err))
    mismatches.push(`${method}: ${err instanceof Error ? err.message : String(err)}`)
    return null
  }
  validatedCalls++
  const errors = []
  validateType(checker, expectedType, result, method, errors)
  if (errors.length > 0) {
    check(`${method} matches RpcMap result type`, false, errors.slice(0, 3).join(' | '))
    mismatches.push(...errors.slice(0, 3))
  } else {
    check(`${method} matches RpcMap result type`, true)
  }
  return result
}

try {
  section('load TS protocol AST & start daemon')
  check(
    'parsed RpcMap result types from src/shared/protocol.ts',
    rpcResultTypes.size >= 180,
    `methods=${rpcResultTypes.size}`
  )
  createTempGitRepo(tempRepo)
  await daemon.start()

  ws = await connectDaemonEvents(daemon.endpoint.port, daemon.endpoint.token, (ev) => {
    receivedEvents.push(ev)
  })

  section('validate live RPC response schemas')
  await callAndValidate('doctor.run')
  await callAndValidate('settings.get')
  await callAndValidate('settings.set', { autoPreempt: false })
  await callAndValidate('costmodel.list')
  await callAndValidate('adapter.list')
  await callAndValidate('adapter.detect')
  await callAndValidate('tool.detect')
  await callAndValidate('resource.list')
  await callAndValidate('log.tail', { limit: 5 })
  await callAndValidate('log.files')
  await callAndValidate('diagnostics.performance')
  await callAndValidate('remote.status')
  await callAndValidate('controller.report')
  await callAndValidate('statistics.report')
  await callAndValidate('quota.history', { since: Date.now() - 7 * 24 * 3_600_000, until: Date.now() })
  await callAndValidate('quality.report')
  await callAndValidate('quality.queue', { filter: 'all', limit: 10, offset: 0 })
  await callAndValidate('quality.batch')
  await callAndValidate('session.list')
  await callAndValidate('conversation.list')
  await callAndValidate('routing.decisions', { limit: 5, offset: 0 })
  await callAndValidate('routing.velocity')
  await callAndValidate('routing.models')
  await callAndValidate('approval.list')

  const w1 = await callAndValidate('worker.create', {
    adapterId: 'claude-code',
    label: 'Contract Claude',
    enabled: false
  })
  const w2 = await callAndValidate('worker.create', {
    adapterId: 'openai-compatible',
    label: 'Contract Codex',
    enabled: false
  })
  await callAndValidate('worker.update', { id: w1.id, patch: { maxConcurrent: 2 } })
  await callAndValidate('fleet.list')
  await callAndValidate('cost.report')
  await callAndValidate('model.options')

  const project = await callAndValidate('project.add', {
    root: tempRepo,
    name: 'contract-proj'
  })
  await callAndValidate('project.list')
  await callAndValidate('project.inspect', { root: tempRepo })
  await callAndValidate('project.workspaceRoot', { root: tempRepo })
  await callAndValidate('project.reload', { id: project.id })
  await callAndValidate('project.flow', { projectId: project.id })
  await callAndValidate('project.setPolicy', { id: project.id, policy: { poolSize: 1 } })

  const task = await callAndValidate('task.create', {
    title: 'Contract verification task',
    projectId: project.id,
    kind: 'conversation',
    prompt: 'Verify live RPC response schema'
  })
  await callAndValidate('task.list')
  await callAndValidate('task.page', { limit: 10, offset: 0 })
  await callAndValidate('task.get', { id: task.id })
  await callAndValidate('task.pendingWork', { id: task.id })
  await callAndValidate('task.update', { id: task.id, patch: { priority: 'P1' } })
  await callAndValidate('task.setPriority', { id: task.id, priority: 'P2' })
  await callAndValidate('task.estimate', { id: task.id })
  await callAndValidate('task.estimatePreview', {
    title: 'Estimate preview check',
    kind: 'debate',
    projectId: project.id,
    seats: [{ workerId: w1.id }, { workerId: w2.id }],
    rounds: 2
  })
  await callAndValidate('task.deleteCheck', { id: task.id })
  await callAndValidate('task.cancel', { id: task.id })
  await callAndValidate('task.resume', { id: task.id })
  await callAndValidate('task.message', { id: task.id, text: 'Follow-up message' })

  const debate = await callAndValidate('task.debate', {
    title: 'Contract debate check',
    prompt: 'Compare README.md against missing.md',
    projectId: project.id,
    rounds: 2,
    exchange: 'full',
    seats: [{ workerId: w1.id }, { workerId: w2.id }]
  })
  if (debate?.task?.id) {
    await callAndValidate('task.debateState', { id: debate.task.id })
  }

  const q = await callAndValidate('question.ask', {
    sessionId: 'contract-session',
    origin: 'ask_human',
    kind: 'text',
    question: 'Proceed with contract check?',
    taskId: task.id,
    waitTimeoutMs: 50
  })
  await callAndValidate('question.list', { taskId: task.id })
  await callAndValidate('question.forTask', { taskId: task.id })
  await callAndValidate('question.answer', { id: q.id, optionIds: [], text: 'yes' })

  const rule = await callAndValidate('approval.addRule', {
    tool: 'bash',
    pattern: 'git status',
    effect: 'allow',
    projectId: project.id
  })
  if (rule?.id) {
    await callAndValidate('approval.removeRule', { id: rule.id })
  }
  await callAndValidate('review.eligibility', { taskId: task.id })
  await callAndValidate('scheduler.tick')
  await callAndValidate('chat.send', { text: 'Contract chat ping' })
  await callAndValidate('chat.history')

  await wait(300)

  section('validate live DaemonEvent WebSocket payloads')
  const seenTypes = new Set(receivedEvents.map((e) => e?.type).filter(Boolean))
  const expectedEventTypes = [
    'worker.changed',
    'project.changed',
    'task.changed',
    'question.opened',
    'question.answered',
    'settings.changed'
  ]
  check(
    'received live DaemonEvent stream covering core lifecycle events',
    expectedEventTypes.every((t) => seenTypes.has(t)),
    `seen=[${[...seenTypes].sort().join(', ')}] count=${receivedEvents.length}`
  )

  const eventErrors = []
  for (let i = 0; i < receivedEvents.length; i++) {
    const ev = receivedEvents[i]
    const local = []
    validateType(checker, daemonEventType, ev, `DaemonEvent[${i}](${ev?.type ?? '?'})`, local)
    if (local.length > 0) eventErrors.push(...local.slice(0, 2))
  }
  check(
    'every received WebSocket event matches DaemonEvent union',
    eventErrors.length === 0,
    eventErrors.length === 0
      ? `validated ${receivedEvents.length} events across ${seenTypes.size} types`
      : eventErrors.slice(0, 5).join(' | ')
  )
  check(
    'validated at least 55 live RPC responses',
    validatedCalls >= 55,
    `validatedCalls=${validatedCalls}`
  )

  await daemon.shutdown()
} finally {
  budget.clear()
  ws?.close()
  await daemon.cleanup()
  if (existsSync(tempRepo)) {
    rmSync(tempRepo, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  }
}

if (summary('rpc-contract') > 0) process.exit(1)
