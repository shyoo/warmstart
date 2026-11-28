import { createHash, randomUUID } from 'node:crypto'
import { existsSync, readFileSync, mkdirSync, writeFileSync } from 'node:fs'
import { basename, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { canonicalPath, samePath } from './fspath.js'
import { proposeChecks } from './projectstack.js'
import { execFileSync } from 'node:child_process'
import type {
  CowCloneConfig,
  DependencyStoreConfig,
  LandingStrategyId,
  Project,
  ProjectConfig,
  Task,
  Vcs
} from '@shared/tasks.js'
import type { ProjectPolicyPatch } from '@shared/tasks.js'
import { PROJECT_IDLE_STATUSES, projectUsesGitBranches, readFinishPolicy, trunkPolicyConflict } from '@shared/tasks.js'
import { normalizeCowCloneConfig, readCowCloneConfig } from './cow.js'
import { normalizeDependencyStoreConfig, readDependencyStoreConfig } from './depstore.js'
import { db, row, rows } from './db.js'
import { emit } from './events.js'
import { log } from './log.js'
import { errorMessage } from '@shared/errors.js'
import { managedWorkspacesDir } from './paths.js'

/**
 * Projects.
 *
 * A project is **a directory plus policy**. Git is optional: branching, committing and parallel
 * workspaces are per-project *capabilities*, not universal assumptions, so a research or
 * media-generation project is a first-class citizen with no repo fiction.
 *
 * Policy is committed at `<root>/.warmstart/project.json` so a collaborator, a second machine or a
 * fresh clone reproduces the same behaviour - a repo can ship an agentyard config the way it ships an
 * `.editorconfig`. Runtime state stays private in the app-data database. ⛔ Nothing secret ever goes
 * in the committed file: no credentials, no account identifiers, no absolute paths outside the repo.
 */

export const PROJECT_CONFIG_RELATIVE = join('.warmstart', 'project.json')

/**
 * The pre-rename spelling, **read and never written**.
 *
 * ⛔ This file lives in the *user's own repository*, which is the one place the rename could not
 * reach: `paths.ts` migrated the data directory and `repointIsolationRoots` moved the rows, but a
 * config committed by a pre-rename build is somebody else's tracked file and moving it is not ours
 * to do. So the old path is read indefinitely, and only the new one is ever written.
 *
 * ⚠️ A project whose config went unread does not look like a missing file; it looks like the
 * scheduler misbehaving. t338 (2026-09-10) landed three runs against real checks and then stopped at
 * *"this project defines no check commands"*, and `awardtracker` was only recovered by renaming its
 * directory by hand.
 */
const LEGACY_PROJECT_CONFIG_RELATIVE = join('.multi_agent_controller', 'project.json')

/**
 * The committed config file, newest spelling first, or `null` when there is none - which is normal
 * and not an error.
 *
 * ⛔ **The only place that knows there are two spellings.** Reading, editing and writing a starter
 * each have to agree on which file is authoritative, and three copies of that precedence drifted
 * into three answers the first time round.
 */
function projectConfigPath(root: string): string | null {
  for (const relative of [PROJECT_CONFIG_RELATIVE, LEGACY_PROJECT_CONFIG_RELATIVE]) {
    const path = join(root, relative)
    if (existsSync(path)) return path
  }
  return null
}

const DEFAULTS = {
  poolSize: 3,
  landingStrategy: 'auto-land' as const,
  landingTarget: 'main'
}

interface ProjectRow {
  id: string
  name: string
  root: string
  vcs: string
  config_json: string
  config_path: string | null
  created_at: number
  archived_at: number | null
  /** Migration 86 (t906). A deleted project is in no list; `getProject` still answers for its history. */
  deleted_at: number | null
  sort_order: number
}

function toProject(r: ProjectRow): Project {
  return {
    id: r.id,
    name: r.name,
    root: r.root,
    vcs: r.vcs as Vcs,
    config: JSON.parse(r.config_json) as ProjectConfig,
    configPath: r.config_path,
    createdAt: r.created_at,
    archivedAt: r.archived_at,
    rootExists: existsSync(r.root)
  }
}

export function listProjects(includeArchived = false): Project[] {
  const sql = includeArchived
    ? 'select * from projects where deleted_at is null order by sort_order, created_at, id'
    : 'select * from projects where archived_at is null and deleted_at is null order by sort_order, created_at, id'
  return rows<ProjectRow>(db().prepare(sql).all()).map(toProject)
}

export function getProject(id: string): Project | null {
  const r = row<ProjectRow>(db().prepare('select * from projects where id = ?').get(id))
  return r ? toProject(r) : null
}

export function requireProject(id: string): Project {
  const p = getProject(id)
  if (!p) throw new Error(`no project '${id}'`)
  return p
}

/**
 * Read `.warmstart/project.json` if it is there, or the pre-rename one.
 * A missing file is normal, not an error.
 */
export function readProjectConfig(root: string): { config: ProjectConfig; path: string | null } {
  const path = projectConfigPath(root)
  if (!path) return { config: { schema_version: 1 }, path: null }
  try {
    const parsed = JSON.parse(readFileSync(path, 'utf8')) as ProjectConfig
    return { config: { ...parsed, schema_version: parsed.schema_version ?? 1 }, path }
  } catch (err) {
    // A malformed config must not stop the project loading; it degrades to defaults and says so.
    log.warn(`project config at ${path} did not parse - using defaults:`, err)
    return { config: { schema_version: 1 }, path: null }
  }
}

/**
 * Detect the version control backend for a project root.
 *
 * ⚠️ Do NOT auto-detect `.jj` yet: a colocated repository (containing both `.git` and `.jj`) stays
 * `'git'`. Until the jj driver is implemented, the §6 VCS migration tool
 * (`transient_docs/t1393-jj-vcs-and-disk-plan_2026-11-15.md` §6) is the only way a project becomes `'jj'`.
 */
export function detectVcs(root: string): Vcs {
  try {
    const out = execFileSync('git', ['rev-parse', '--is-inside-work-tree'], {
      cwd: root,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      windowsHide: true
    })
    return out.trim() === 'true' ? 'git' : 'none'
  } catch {
    return 'none'
  }
}

export function addProject(input: { root: string; name?: string; vcs?: Vcs }): Project {
  // ⚠️ Canonical here too, because everything else is derived from it. `resolve` keeps whatever case
  // the caller supplied, and a project added from a shell sitting in `c:\Dev\…` is stored that way
  // forever.
  const root = canonicalPath(input.root)
  if (!existsSync(root)) throw new Error(`directory does not exist: ${root}`)

  const existing = row<ProjectRow>(db().prepare('select * from projects where root = ?').get(root))
  if (existing) {
    // ⚠️ Adding the folder again is the obvious way to bring back an archived project (t901). Before,
    // it reloaded the row and left it archived, so the project stayed hidden however often it was added.
    // ⛔ A deleted one comes back the same way (t906): `root` is unique, so the alternative would be
    // a second row fighting the first for the folder, and the history would stay out of reach.
    if (existing.deleted_at !== null) {
      db().prepare('update projects set deleted_at = null where id = ?').run(existing.id)
      if (input.name?.trim()) renameProject(existing.id, input.name)
      log.info(`restored deleted project ${existing.name} at ${root}`)
    }
    if (existing.archived_at !== null || existing.deleted_at !== null) return unarchiveProject(existing.id)
    return reloadProject(existing.id)
  }

  const { config, path } = readProjectConfig(root)
  const vcs = input.vcs ?? config.vcs ?? detectVcs(root)
  const name = input.name?.trim() || config.name || basename(root)
  const id = randomUUID()
  const now = Date.now()

  db()
    .prepare(
      `insert into projects (id, name, root, vcs, config_json, config_path, created_at, sort_order)
       values (?, ?, ?, ?, ?, ?, ?, coalesce((select max(sort_order) + 1 from projects), 0))`
    )
    .run(id, name, root, vcs, JSON.stringify(config), path, now)

  log.info(`added project ${name} (${vcs}) at ${root}`)
  const project = requireProject(id)
  emit({ type: 'project.changed', project })
  return project
}

/** Persist the complete visible project order; omitted archived rows retain their relative tail. */
export function reorderProjects(ids: string[]): Project[] {
  const all = listProjects(true)
  const known = new Map(all.map((project) => [project.id, project]))
  const seen = new Set<string>()
  const ordered: Project[] = []
  for (const id of ids) {
    const project = known.get(id)
    if (!project || project.archivedAt !== null) throw new Error(`no active project '${id}'`)
    if (seen.has(id)) throw new Error(`project '${project.name}' listed twice in an ordering`)
    seen.add(id)
    ordered.push(project)
  }
  const active = all.filter((project) => project.archivedAt === null)
  if (ordered.length !== active.length) throw new Error('an ordering must include every active project')
  for (const project of all) if (!seen.has(project.id)) ordered.push(project)

  const conn = db()
  const write = conn.prepare('update projects set sort_order = ? where id = ?')
  conn.exec('begin immediate')
  try {
    ordered.forEach((project, index) => write.run(index, project.id))
    conn.exec('commit')
  } catch (error) {
    conn.exec('rollback')
    throw error
  }
  const result = listProjects()
  // One event is enough: project consumers re-read the ordered list. Emitting one per rewritten row
  // would turn a single drag into N concurrent fleet refreshes in every open window.
  const changed = result.find((project, index) => active[index]?.id !== project.id)
  if (changed) emit({ type: 'project.changed', project: changed })
  return result
}

function isBranchVcs(vcs: Vcs | undefined): vcs is 'git' | 'jj' {
  return vcs === 'git' || vcs === 'jj'
}

function reloadedVcs(current: Vcs, configured: Vcs | undefined): Vcs {
  if (!configured) return current
  // Local git <-> jj migrations keep `projects.vcs` per-machine without rewriting `.warmstart/project.json`.
  if (isBranchVcs(current) && isBranchVcs(configured)) return current
  return configured
}

/** Re-read the committed config from disk. Called on demand and before dispatching into a project. */
export function reloadProject(id: string): Project {
  const project = requireProject(id)
  const { config, path } = readProjectConfig(project.root)
  db()
    .prepare('update projects set config_json = ?, config_path = ?, vcs = ? where id = ?')
    .run(JSON.stringify(config), path, reloadedVcs(project.vcs, config.vcs), id)
  const updated = requireProject(id)
  emit({ type: 'project.changed', project: updated })
  return updated
}

/**
 * Point an existing project at a directory it was moved or renamed to.
 *
 * ⛔ **The identity that survives is the project row, not the path.** A directory rename outside
 * Warmstart — `c:\Dev\magic_writer` becoming `c:\Dev\inkland` — leaves `root` pointing at nothing;
 * `toProject`'s `rootExists` is how that gets noticed, and this is how it gets fixed, by re-pointing
 * the same project id at the directory it now lives in rather than losing its task history to a
 * freshly `addProject`-ed one. Refuses a directory another project already claims, the same guard
 * `addProject` applies on create. Committed config and VCS are re-read from the new location, same as
 * `reloadProject` — a moved repository can carry a different `.warmstart/project.json` if the operator
 * edited it by hand at the new path before pointing Warmstart there.
 *
 * ⚠️ Does not move or rediscover the workspace pool. Existing pooled worktrees under the *old*
 * `<root>_workspaces` are left where they are — deleting them could destroy in-progress work — and
 * the next dispatch creates a fresh pool under the new root's default. Unmerged branches in the old
 * pool surface under Loose ends, same as any other stray worktree.
 */
export function relocateProject(id: string, newRoot: string): Project {
  const project = requireProject(id)
  const root = canonicalPath(newRoot)
  if (!existsSync(root)) throw new Error(`directory does not exist: ${root}`)

  const existing = row<ProjectRow>(db().prepare('select * from projects where root = ?').get(root))
  if (existing && existing.id !== id) {
    throw new Error(`'${existing.name}' is already registered at ${root}`)
  }

  if (!samePath(project.root, root)) log.info(`relocated project ${project.name} from ${project.root} to ${root}`)

  const { config, path } = readProjectConfig(root)
  db()
    .prepare('update projects set root = ?, config_json = ?, config_path = ?, vcs = ? where id = ?')
    .run(root, JSON.stringify(config), path, reloadedVcs(project.vcs, config.vcs), id)
  const updated = requireProject(id)
  emit({ type: 'project.changed', project: updated })
  return updated
}

/**
 * `reloadProject` for a caller holding only a task's `projectId`, where the project may be gone.
 *
 * ⛔ **The landing decision reads config through this, never through `getProject`.** `config_json`
 * is a cache of a file in the *user's own repo*, and the row is only refreshed on a cold dispatch —
 * a warm session resumes above that line (see `dispatch`), so a task that ran all afternoon on one
 * conversation can reach its finish gate on a config read hours earlier. ⭐ t338, 2026-09-10: the
 * rename moved `.multi_agent_controller/project.json` to `.warmstart/project.json` while a
 * pre-rename daemon was running; its next reload found neither path, cached
 * `{schema_version: 1}`, and the new build never re-read it because every dispatch was warm. Three
 * runs landed against real checks, then the same branch stopped at *"this project defines no check
 * commands"* — a hold with no fault in the work and nothing the agent could do about it.
 */
export function reloadProjectIfPresent(id: string): Project | null {
  return getProject(id) ? reloadProject(id) : null
}

/** Archived projects only, in their stored order. `project.list` never returns these. */
export function listArchivedProjects(): Project[] {
  return listProjects(true).filter((project) => project.archivedAt !== null)
}

/**
 * Why this project may not be archived now, or null when it may.
 *
 * ⛔ **Checked before anything is pruned, and again by `archiveProject`.** A project that still holds
 * a task able to dispatch, run or land is refused (`holdsProjectOpen`, t901). Archiving hides the
 * project, and a hidden project must not spend tokens.
 */
export function archiveRefusal(id: string): string | null {
  return requireProject(id).archivedAt !== null ? null : openTasksRefusal(id, 'archiving')
}

function openTasksRefusal(id: string, verb: string): string | null {
  const project = requireProject(id)
  const idle = PROJECT_IDLE_STATUSES.map(() => '?').join(', ')
  const open = row<{ n: number }>(
    db()
      .prepare(`select count(*) as n from tasks where project_id = ? and deleted_at is null and status not in (${idle})`)
      .get(id, ...PROJECT_IDLE_STATUSES)
  )?.n ?? 0
  if (open === 0) return null
  return `${project.name} has ${open} unfinished ${open === 1 ? 'task' : 'tasks'}; finish or cancel ${open === 1 ? 'it' : 'them'} before ${verb}`
}

export function archiveProject(id: string): Project {
  const refusal = archiveRefusal(id)
  if (refusal) throw new Error(refusal)
  const current = requireProject(id)
  if (current.archivedAt !== null) return current
  db().prepare('update projects set archived_at = ? where id = ?').run(Date.now(), id)
  const project = requireProject(id)
  emit({ type: 'project.changed', project })
  return project
}

/**
 * Give a project a new display name (t906).
 *
 * ⚠️ The name lives on the row, on this install. `project.json`'s `name` only seeds it when the
 * project is first added, so a rename never edits a committed file somebody else pulls.
 */
export function renameProject(id: string, name: string): Project {
  const current = requireProject(id)
  const next = name.trim()
  if (!next) throw new Error('a project needs a name')
  if (next.length > 200) throw new Error('a project name is at most 200 characters')
  if (next === current.name) return current
  db().prepare('update projects set name = ? where id = ?').run(next, id)
  log.info(`renamed project ${current.name} to ${next}`)
  const project = requireProject(id)
  emit({ type: 'project.changed', project })
  return project
}

/**
 * Why this project may not be deleted now, or null when it may.
 *
 * ⛔ The same rule as archiving: a project holding a task that can still dispatch, run or land is
 * refused, because deleting hides it and a hidden project must not spend tokens or land work.
 */
export function deleteRefusal(id: string): string | null {
  // ⚠️ Archived or not: a reply to a finished task can still re-run it in an archived project.
  return openTasksRefusal(id, 'deleting')
}

/**
 * Remove a project from Warmstart (t906).
 *
 * ⛔ **Soft, and nothing on disk.** Delete is human-only and soft by default, and never removes runs.
 * The repository, its branches and stashes are untouched; tasks, runs and landings keep naming the
 * row, so `getProject` still answers for them. The project leaves every list — active, archived and
 * all — and adding its folder again restores it. The caller prunes a managed pool first, exactly as
 * archiving does, and only after the refusal has been checked.
 */
export function deleteProject(id: string): Project {
  const refusal = deleteRefusal(id)
  if (refusal) throw new Error(refusal)
  const already = row<{ deleted_at: number | null }>(db().prepare('select deleted_at from projects where id = ?').get(id))
  if (already?.deleted_at != null) return requireProject(id)
  const now = Date.now()
  db()
    .prepare('update projects set deleted_at = ?, archived_at = coalesce(archived_at, ?) where id = ?')
    .run(now, now, id)
  const project = requireProject(id)
  log.info(`deleted project ${project.name} (soft; ${project.root} is untouched)`)
  emit({ type: 'project.changed', project })
  return project
}

/** Back into the active list, at the end of the order. */
export function unarchiveProject(id: string): Project {
  const current = requireProject(id)
  if (current.archivedAt === null) return current
  db()
    .prepare(
      `update projects set archived_at = null,
         sort_order = coalesce((select max(sort_order) + 1 from projects where archived_at is null), 0)
       where id = ?`
    )
    .run(id)
  return reloadProject(id)
}

/**
 * Write a starter `.warmstart/project.json`. Offered rather than assumed: a project that has not
 * asked for one runs on defaults, and defaults that live in code are easier to change than defaults
 * that have been copied into fifty repositories.
 */
export function writeStarterConfig(id: string): string {
  const project = requireProject(id)
  // ⛔ An existing config is never clobbered, **including a pre-rename one**. A starter written over
  // the top of it would not overwrite the old file, but it would shadow it - `projectConfigPath`
  // prefers the new path - so the project would silently fall back to starter defaults. Returning the
  // old path is also the honest answer to "which file configures this project": that one, until
  // something edits it, at which point `editProjectConfig` promotes it.
  const existing = projectConfigPath(project.root)
  if (existing) return existing

  const dir = join(project.root, '.warmstart')
  mkdirSync(dir, { recursive: true })
  const path = join(dir, 'project.json')

  const starter: ProjectConfig = {
    schema_version: 1,
    name: project.name,
    vcs: project.vcs,
    objective: 'balanced',
    ...(projectUsesGitBranches(project)
      ? {
          workspaces: { poolSize: DEFAULTS.poolSize },
          // ⚠️ `finish`, not the pre-2026-08-28 `strategy`. A starter file should be written in
          // the spelling the tool actually reasons in; the old one is read for compatibility only.
          landing: { finish: 'inherit' as const, target: DEFAULTS.landingTarget }
        }
      : {}),
    prepare: [],
    // ⛔ Proposed from this project's own `package.json`, and it lands in a file the operator
    // is about to read. An empty list means the verifying policies verify nothing, so the useful
    // default is a suggestion to edit rather than a blank to overlook.
    check: proposeChecks(project.root),
    permission: { allow: [] }
  }
  writeFileSync(path, `${JSON.stringify(starter, null, 2)}\n`)
  reloadProject(id)
  return path
}

/**
 * Write a project's check commands into its `project.json`.
 *
 * ⛔ The first write path this app has ever had into that file, so it is deliberately narrow: it
 * reads what is there, replaces exactly one key, and writes it back. Everything else in the file -
 * including comments a person added to their own copy - is whatever `JSON.parse`/`stringify` makes
 * of it, which is why this refuses rather than guessing when the file cannot be parsed.
 *
 * ⚠️ The file is committed to the repository it configures. Changing it here changes it for everyone
 * who pulls, which is correct - the check list is a property of the project, not of this install.
 */
export function setProjectChecks(id: string, checks: string[]): Project {
  return editProjectConfig(id, (config, project) => {
    // ⚠️ Trimmed and emptied of blanks, because a stray empty string in this array is a shell command
    // that runs nothing and fails, which would block every landing on the project.
    config.check = checks.map((c) => c.trim()).filter(Boolean)
    log.info(`project ${project.name}: ${config.check.length} check command(s) written`)
  })
}

/**
 * Write the post-landing list into the project's committed `project.json`.
 *
 * ⚠️ Trimmed and emptied of blanks for the same reason as the check list: an empty string here
 * is a shell command that runs nothing and fails, which would report a red post-landing step
 * after every merge on the project.
 */
export function setProjectPostLanding(id: string, commands: string[]): Project {
  return editProjectConfig(id, (config, project) => {
    config.postLanding = commands.map((c) => c.trim()).filter(Boolean)
    log.info(`project ${project.name}: ${config.postLanding.length} post-landing command(s) written`)
  })
}

/**
 * Read `project.json`, let a caller change part of it, write it back, reload.
 *
 * ⛔ **Narrow on purpose.** It reads what is there, hands the parsed object to one mutator, and
 * writes it back — everything the mutator did not touch survives, and a file that does not parse
 * makes this throw rather than overwrite work somebody hand-edited.
 *
 * ⚠️ The file is committed to the repository it configures, so a change here is a change for
 * everyone who pulls. That is correct: these are properties of the project, not of this install.
 */
function editProjectConfig(
  id: string,
  mutate: (config: ProjectConfig, project: Project) => void
): Project {
  const project = requireProject(id)
  const dir = join(project.root, '.warmstart')
  const path = join(dir, 'project.json')

  // ⛔ Seeded from whichever file `readProjectConfig` would have read, which may be the pre-rename
  // one, and then written to the new path - read old, write new, never write old. Starting from a
  // bare `{schema_version: 1}` because the *new* path is absent would drop every key a pre-rename
  // config had, and the read would have just reported those keys to the UI: the operator would watch
  // the tool forget a setting it was displaying a moment earlier. The old file is left where it is,
  // because it is tracked in a repository that is not ours.
  const source = projectConfigPath(project.root)

  let config: ProjectConfig
  if (source) {
    try {
      config = JSON.parse(readFileSync(source, 'utf8')) as ProjectConfig
    } catch (err) {
      throw new Error(
        `${source} is not valid JSON, so this will not overwrite it: ` +
          (errorMessage(err)),
        { cause: err }
      )
    }
    if (source !== path) {
      log.info(`project ${project.name}: promoting ${source} to ${path}; the old file is now ignored`)
    }
  } else {
    config = { schema_version: 1, name: project.name, vcs: project.vcs }
  }
  mkdirSync(dir, { recursive: true })

  mutate(config, project)
  writeFileSync(path, `${JSON.stringify(config, null, 2)}
`)
  return reloadProject(id) ?? project
}

/**
 * Per-project policy, set from the app rather than by hand-editing JSON.
 *
 * ⛔ **Every field here is one a project may already override in `project.json`** — this writes the
 * same keys the resolvers already read, in the same spellings, so a project configured from the UI
 * and one configured by an editor are the same file. Nothing new is invented at this tier.
 *
 * ⛔ `inherit` is written as the literal string, never as a deleted key. The two are the same to
 * every resolver, but only one of them survives a fleet default changing later with the operator's
 * decision still legible — *this project deliberately follows the fleet* is worth keeping.
 *
 * ⚠️ Validated here rather than trusted from the renderer, because the daemon's RPC surface is not
 * only reachable from it, and a bad `finish` string would resolve to `inherit` silently forever.
 */

export function setProjectPolicy(id: string, patch: ProjectPolicyPatch): Project {
  return editProjectConfig(id, (config, project) => {
    if (patch.finish !== undefined) {
      const finish = readFinishPolicy(patch.finish)
      if (!finish) throw new Error(`not a finish policy: ${String(patch.finish)}`)
      config.landing = { ...config.landing, finish }
      // ⛔ The pre-2026-08-28 key is dropped the moment the new one is set from here. Leaving both
      // would be harmless to `projectFinishChoice`, which prefers `finish` — but a person reading
      // their own committed file would see two answers to one question.
      delete config.landing.strategy
    }
    if (patch.landingTarget !== undefined) {
      const target = patch.landingTarget.trim()
      if (!target) throw new Error('landing target cannot be empty')
      config.landing = { ...config.landing, target }
    }
    if (patch.pushRemote !== undefined) {
      const remote = patch.pushRemote?.trim()
      // ⚠️ `origin` is written as no key: it is what an absent key already means, and a file that
      // spelled it out would read as a fork that is not there.
      if (remote && !/^[A-Za-z0-9_.-]+$/.test(remote)) throw new Error(`not a remote name: ${remote}`)
      config.landing = { ...config.landing }
      if (remote && remote !== 'origin') config.landing.pushRemote = remote
      else delete config.landing.pushRemote
    }
    if (patch.upstreamRemote !== undefined) {
      const remote = patch.upstreamRemote?.trim()
      // ⛔ Never `origin`: under this key origin is the operator's fork, and naming it as the
      // upstream too would make every landing a contribution to somebody else's repository.
      if (remote && (!/^[A-Za-z0-9_.-]+$/.test(remote) || remote === 'origin')) {
        throw new Error(`not an upstream remote name: ${remote}`)
      }
      config.landing = { ...config.landing }
      if (remote) config.landing.upstreamRemote = remote
      else delete config.landing.upstreamRemote
    }
    if (patch.forkOnly !== undefined) {
      const paths = readForkOnly(patch.forkOnly ?? [])
      const bad = (patch.forkOnly ?? []).map((p) => p.trim()).filter((p) => p && !paths.includes(p.replace(/\\/g, '/')))
      if (bad.length > 0) throw new Error(`not a path inside the repository: ${bad.join(', ')}`)
      config.landing = { ...config.landing }
      if (paths.length > 0) config.landing.forkOnly = paths
      else delete config.landing.forkOnly
    }
    if (patch.finishInstruction !== undefined) {
      const instruction = patch.finishInstruction?.trim()
      config.landing = { ...config.landing }
      // ⚠️ Empty means *use the default instruction*, which is an absent key rather than an empty
      // string — `finishInstructionFor` falls back on falsy, and an empty string in the file reads
      // as "this project tells the agent nothing", which is not a thing anybody means.
      if (instruction) config.landing.finishInstruction = instruction
      else delete config.landing.finishInstruction
    }
    if (patch.sessionShare !== undefined) {
      if (!['on', 'off', 'inherit'].includes(patch.sessionShare)) {
        throw new Error(`not a sharing choice: ${String(patch.sessionShare)}`)
      }
      config.session = { ...config.session, share: patch.sessionShare }
    }
    if (patch.completion !== undefined) {
      if (!['autonomous', 'checkpointed', 'inherit'].includes(patch.completion)) {
        throw new Error(`not a completion mode: ${String(patch.completion)}`)
      }
      config.session = { ...config.session, completion: patch.completion }
    }
    if (patch.workspaceMode !== undefined) {
      if (!['worktree', 'trunk'].includes(patch.workspaceMode)) {
        throw new Error(`not a workspace mode: ${String(patch.workspaceMode)}`)
      }
      // ⚠️ `worktree` is written as no key, like the other derived defaults: an absent key already
      // means it, and a file that never mentioned the mode should not gain a line by being saved.
      config.workspaces = { ...config.workspaces, mode: patch.workspaceMode }
      if (patch.workspaceMode === 'worktree') delete config.workspaces.mode
    }
    // ⛔ Checked after both halves of the patch are applied, so turning trunk mode on and the pull
    // request level off in one save is allowed, and either one alone into the conflict is not.
    if (config.workspaces?.mode === 'trunk' && projectUsesGitBranches(project)) {
      const finish = config.landing?.finish ? readFinishPolicy(config.landing.finish) : null
      const conflict = finish && finish !== 'inherit' ? trunkPolicyConflict(finish) : null
      if (conflict) throw new Error(`this project defaults to the trunk: ${conflict}`)
    }
    if (patch.poolSize !== undefined) {
      const size = Math.trunc(patch.poolSize)
      // ⚠️ Zero is a real choice, not a missing value: a pool of zero is trunk-only — no worktrees
      // at all, every task takes the trunk lease. See `projectTrunkOnly` and `prunePoolWorktrees`.
      if (!Number.isFinite(size) || size < 0 || size > 32) {
        throw new Error(`workspace pool size must be between 0 and 32, not ${String(patch.poolSize)}`)
      }
      config.workspaces = { ...config.workspaces, poolSize: size }
    }
    if (patch.workspaceRoot !== undefined) {
      const rel = relativeWorkspaceRoot(project.root, patch.workspaceRoot)
      config.workspaces = { ...config.workspaces, root: rel ?? undefined }
      // ⛔ The derived default is written as *no key*, not as a stored copy of itself. A clone in a
      // directory with a different name then derives its own sibling, which is the whole reason
      // `policyFor` derives it rather than storing it.
      if (rel === null) delete config.workspaces.root
      if (rel !== null) delete config.workspaces.location
    }
    if (patch.workspaceLocation === 'managed') {
      config.workspaces = { ...config.workspaces, location: 'managed' }
      delete config.workspaces.root
    } else if (patch.workspaceLocation === 'custom') {
      config.workspaces = { ...config.workspaces }
      delete config.workspaces.location
    }
    if (patch.pruneOnRelease !== undefined) {
      const normalized: string[] = []
      const bad: string[] = []
      for (const raw of patch.pruneOnRelease ?? []) {
        if (typeof raw !== 'string') continue
        const trimmed = raw.trim()
        if (!trimmed) continue
        const clean = normalizePruneDir(trimmed)
        if (!clean) bad.push(trimmed)
        else if (!normalized.includes(clean)) normalized.push(clean)
      }
      if (bad.length > 0) {
        throw new Error(`not a repo-relative directory inside the workspace: ${bad.join(', ')}`)
      }
      config.workspaces = { ...config.workspaces }
      if (normalized.length > 0) config.workspaces.pruneOnRelease = normalized
      else delete config.workspaces.pruneOnRelease
    }
    if (patch.dependencyStore !== undefined) {
      const normalized = normalizeDependencyStoreConfig(patch.dependencyStore)
      config.workspaces = { ...config.workspaces }
      if (normalized) config.workspaces.dependencyStore = normalized
      else delete config.workspaces.dependencyStore
    }
    if (patch.cow !== undefined) {
      const normalized = normalizeCowCloneConfig(patch.cow)
      config.workspaces = { ...config.workspaces }
      if (normalized && (normalized.enabled || (normalized.seedPaths?.length ?? 0) > 0)) {
        config.workspaces.cow = normalized
      } else {
        delete config.workspaces.cow
      }
    }
    if (patch.prepare !== undefined) {
      config.prepare = patch.prepare.map((c) => c.trim()).filter(Boolean)
    }
    if (patch.quotaAutoResume !== undefined) {
      if (typeof patch.quotaAutoResume !== 'boolean') {
        throw new Error(`not a boolean: ${String(patch.quotaAutoResume)}`)
      }
      if (patch.quotaAutoResume) delete config.quota?.autoResume
      else config.quota = { ...config.quota, autoResume: false }
      if (config.quota && Object.keys(config.quota).length === 0) delete config.quota
    }
    if (patch.promptOrientation !== undefined) {
      if (!['auto', 'off'].includes(patch.promptOrientation)) {
        throw new Error(`not an orientation choice: ${String(patch.promptOrientation)}`)
      }
      config.prompt = { ...config.prompt, orientation: patch.promptOrientation }
    }
    if (patch.promptSeed !== undefined) {
      const seed = patch.promptSeed?.trim()
      config.prompt = { ...config.prompt }
      // ⚠️ Empty means *this project has no seed*, which is an absent key rather than an empty
      // string — the same rule `finishInstruction` follows. An empty string in a committed file
      // reads as a decision somebody made, and `projectSeedPrompt` would ignore it anyway.
      if (seed) config.prompt.seed = seed
      else delete config.prompt.seed
      // ⚠️ And a `prompt` object left holding nothing is deleted with it, so clearing the seed on a
      // project that never touched `orientation` leaves the file as it was rather than gaining an
      // empty stanza nobody wrote.
      if (Object.keys(config.prompt).length === 0) delete config.prompt
    }
    log.info(`project ${project.name}: policy updated (${Object.keys(patch).join(', ')})`)
  })
}

// ------------------------------------------------------------------ the workspace root

/**
 * Where a project's pooled worktrees go when nothing says otherwise.
 *
 * ⛔ **One derivation, and both the resolver and the wizard read it.** `policyFor` had this inline
 * and the add form needs the same answer *before* a project exists, so a second copy in the
 * renderer would be a second definition of where the worktrees are — the kind of split that put the
 * same directory into `sessions.cwd` under two spellings once already.
 */
export function defaultWorkspaceRoot(root: string): string {
  return canonicalPath(`${canonicalPath(root)}_workspaces`)
}

/** The path identifies the repository without storing a machine path in project.json. */
export function managedWorkspaceRoot(root: string): string {
  const canonical = canonicalPath(root)
  const digest = createHash('sha256').update(process.platform === 'win32' ? canonical.toLowerCase() : canonical).digest('hex').slice(0, 12)
  const label = basename(canonical).replace(/[^a-zA-Z0-9_-]/g, '-').slice(0, 40) || 'project'
  return join(managedWorkspacesDir(), `${label}-${digest}`)
}

/**
 * The chosen workspace root as it would be written into the committed file: relative, forward
 * slashed, or `null` for *this is the default, write no key*.
 *
 * ⛔ **Never absolute.** `project.json` is pulled by every clone and every machine; an absolute path
 * in it is a fact about one disk. On win32 a location on another drive has no relative spelling at
 * all, and this refuses rather than falling back to the absolute one.
 */
export function relativeWorkspaceRoot(projectRoot: string, chosen: string): string | null {
  const trimmed = chosen.trim()
  if (!trimmed) return null

  const base = canonicalPath(projectRoot)
  const absolute = canonicalPath(resolve(base, trimmed))
  if (samePath(absolute, defaultWorkspaceRoot(base))) return null
  if (samePath(absolute, base)) {
    throw new Error('the workspace directory cannot be the project directory itself')
  }

  const rel = relative(base, absolute)
  if (!rel || isAbsolute(rel)) {
    throw new Error(
      `the workspace directory must be on the same drive as the project, so it can be recorded ` +
        `relatively in project.json: ${absolute}`
    )
  }
  return rel.split(sep).join('/')
}

// ------------------------------------------------------------------ resolved policy

export interface ProjectPolicy {
  poolSize: number
  workspaceRoot: string
  /** Repo-relative ignored directory names pruned on pool slot release (empty by default). */
  pruneOnRelease: string[]
  /** Optional shared dependency store config (`workspaces.dependencyStore`). */
  dependencyStore: DependencyStoreConfig | null
  /** Optional copy-on-write slot cloning config (`workspaces.cow`). */
  cow: CowCloneConfig | null
  prepare: string[]
  /** Flattened check commands from `checkStages` (`checkGroups` when provided, else `check`). */
  check: string[]
  /** Normalized staged check commands (`checkGroups` when provided, else `check` as singletons). */
  checkStages: string[][]
  postLanding: string[]
  /** See `ProjectConfig.quota`. */
  quotaAutoResume: boolean
  /**
   * ⚠️ The pre-2026-08-28 project field, and only a **fallback**. The resolved finish policy
   * chooses the strategy now (`strategyFor`); this is consulted only for `custom`, where the tool is
   * tidying up behind an instruction the agent was given.
   */
  landingStrategy: LandingStrategyId
  landingTarget: string
  /** See `ProjectConfig.landing.pushRemote`. Null means `origin`. */
  pushRemote: string | null
  /** See `ProjectConfig.landing.upstreamRemote`. Null means `origin` is the repository itself. */
  upstreamRemote: string | null
  /** See `ProjectConfig.landing.forkOnly`. Empty when none are named. */
  forkOnly: string[]
  allowRules: string[]
  denyRules: string[]
  env: Record<string, string | number>
}

/**
 * The committed config with defaults filled in. Everything downstream reads this, never the raw
 * JSON, so an absent key and a default value are the same thing to a caller.
 */
/**
 * The ref this task's work lands onto: its own if it has one, otherwise the project's.
 *
 * ⛔ **One resolver, and every reader goes through it.** `landingTarget` had 24 production readers
 * when this was written, and the failure mode of missing one is documented in this repository by
 * name: two reference points in one finish path, and the silent one won — t22, 2026-08-29, where
 * `decideFinish` read the local `main` and `landTask` read `origin/main` 109ms later and the task
 * reported success. A split whose children are *cut from* the plan branch by one path and *measured
 * against* `main` by another reproduces that exactly.
 *
 * ⭐ Provably inert for everything that is not a split: `Task.landingTarget` is null on every row
 * that existed before it, so this returns the project's answer unchanged.
 *
 * ⚠️ Takes a partial task rather than a `Task`, because three of its callers hold nothing else —
 * `baseRef` is asked for a base before the task row is loaded, and widening them all to fetch one
 * would put a query in the dispatch path for a field that is null.
 */
export function landingTargetFor(
  task: Pick<Task, 'landingTarget'> | null | undefined,
  project: Pick<Project, 'config'>
): string {
  const own = task?.landingTarget?.trim()
  return own && own.length > 0 ? own : projectLandingTarget(project)
}

/** The target alone needs no filesystem/workspace policy resolution. */
export function projectLandingTarget(project: Pick<Project, 'config'>): string {
  return project.config.landing?.target ?? DEFAULTS.landingTarget
}

/**
 * `landing.forkOnly` as git will read it: forward slashes, no duplicates, and nothing that could
 * reach outside the repository or turn into pathspec magic — each becomes `:(glob)<path>`
 * (`forkOnlyPathspecs`, `upstream.ts`), so a leading `:` or `/`, a drive or a `..` is dropped.
 */
export function readForkOnly(raw: unknown): string[] {
  if (!Array.isArray(raw)) return []
  const out: string[] = []
  for (const item of raw) {
    if (typeof item !== 'string') continue
    const path = item.trim().replace(/\\/g, '/')
    if (!path || path.startsWith(':') || path.startsWith('/') || /^[A-Za-z]:/.test(path)) continue
    if (path.split('/').includes('..')) continue
    if (!out.includes(path)) out.push(path)
  }
  return out
}

/** Normalize one repo-relative directory entry for `workspaces.pruneOnRelease`, or null if unsafe. */
function normalizePruneDir(raw: string): string | null {
  const path = raw
    .trim()
    .replace(/\\/g, '/')
    .replace(/^(\.\/)+/, '')
    .replace(/\/+$/, '')
  if (!path || path === '.' || path.startsWith(':') || path.startsWith('/') || /^[A-Za-z]:/.test(path)) {
    return null
  }
  const parts = path.split('/').filter(Boolean)
  if (parts.length === 0 || parts.includes('..') || parts.includes('.')) return null
  // ⛔ Never delete VCS internals even if configured by mistake: `.git`, and `.jj` for a
  // colocated jj project (t1393). Case-folded, because NTFS and APFS are case-insensitive.
  const first = (parts[0] ?? '').toLowerCase()
  if (first === '.git' || first === '.jj') return null
  return parts.join('/')
}

/**
 * `workspaces.pruneOnRelease` as validated repo-relative directory paths: forward-slashed,
 * deduplicated, empty by default, never escaping the workspace or touching `.git`.
 */
export function readPruneOnRelease(raw: unknown): string[] {
  if (!Array.isArray(raw)) return []
  const out: string[] = []
  for (const item of raw) {
    if (typeof item !== 'string') continue
    const clean = normalizePruneDir(item)
    if (clean && !out.includes(clean)) out.push(clean)
  }
  return out
}

/**
 * Staged check commands: non-empty `checkGroups` arrays when supplied, otherwise each non-empty
 * `check` command in its own sequential singleton stage.
 */
export function readCheckStages(checkGroups: unknown, check: string[]): string[][] {
  if (Array.isArray(checkGroups)) {
    const stages: string[][] = []
    for (const group of checkGroups) {
      if (!Array.isArray(group)) continue
      const cmds: string[] = []
      for (const item of group) {
        if (typeof item !== 'string') continue
        const trimmed = item.trim()
        if (trimmed) cmds.push(trimmed)
      }
      if (cmds.length > 0) stages.push(cmds)
    }
    if (stages.length > 0) return stages
  }
  return check
    .map((cmd) => (typeof cmd === 'string' ? cmd.trim() : ''))
    .filter(Boolean)
    .map((cmd) => [cmd])
}

export function checkCommandsFor(project: Pick<Project, 'config'>): string[] {
  return readCheckStages(project.config.checkGroups, project.config.check ?? []).flat()
}

export function policyFor(project: Project): ProjectPolicy {
  const c = project.config
  const checkStages = readCheckStages(c.checkGroups, c.check ?? [])
  return {
    // A non-git project is a pool of one over its own directory - no special case anywhere else.
    // ⛔ A git pool may be zero (trunk-only); only the fallback default is at least one, and the
    // non-git pool is always exactly one. Clamping here would silently resurrect a pool the operator
    // just removed.
    poolSize: projectUsesGitBranches(project) ? Math.max(0, c.workspaces?.poolSize ?? DEFAULTS.poolSize) : 1,
    // ⛔ Canonical, and note the two branches did not agree before it. `resolve` returns an absolute
    // config value in *its* case, while the fallback concatenates onto `project.root` in whatever
    // case that was stored — so adding a `workspaces.root` to a project.json silently changed the
    // spelling of every worktree path, and this install ended up with the same directory recorded
    // both ways in `sessions.cwd`.
    workspaceRoot: c.workspaces?.location === 'managed'
      ? managedWorkspaceRoot(project.root)
      : c.workspaces?.root
      ? canonicalPath(resolve(project.root, c.workspaces.root))
      : defaultWorkspaceRoot(project.root),
    pruneOnRelease: readPruneOnRelease(c.workspaces?.pruneOnRelease),
    dependencyStore: readDependencyStoreConfig(c.workspaces?.dependencyStore),
    cow: readCowCloneConfig(c.workspaces?.cow),
    prepare: c.prepare ?? [],
    check: checkStages.flat(),
    checkStages,
    postLanding: c.postLanding ?? [],
    quotaAutoResume: c.quota?.autoResume !== false,
    landingStrategy: c.landing?.strategy ?? DEFAULTS.landingStrategy,
    landingTarget: projectLandingTarget(project),
    pushRemote: c.landing?.pushRemote?.trim() && c.landing.pushRemote.trim() !== 'origin' ? c.landing.pushRemote.trim() : null,
    upstreamRemote:
      c.landing?.upstreamRemote?.trim() && c.landing.upstreamRemote.trim() !== 'origin'
        ? c.landing.upstreamRemote.trim()
        : null,
    forkOnly: readForkOnly(c.landing?.forkOnly),
    allowRules: c.permission?.allow ?? [],
    denyRules: c.permission?.deny ?? [],
    env: c.env ?? {}
  }
}
