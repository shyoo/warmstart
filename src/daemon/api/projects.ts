/** Projects: registration, configuration, checks and the flow view. */
import type { Project, ProjectPolicyPatch } from '@shared/tasks.js'
import { projectUsesGitBranches } from '@shared/tasks.js'
import { addProject, archiveProject, archiveRefusal, deleteProject, deleteRefusal, listArchivedProjects, listProjects, relocateProject, reloadProject, renameProject, reorderProjects, requireProject, setProjectChecks, setProjectPolicy, setProjectPostLanding, unarchiveProject, writeStarterConfig } from '../projects.js'
import { proposeChecks } from '../projectstack.js'
import { cloneProject, cloneReadiness, createProject, inspectProjectDirectory, makeForkHome, proposeProjectDocs, workspaceRootReport } from '../projectsetup.js'
import { flowWorkspaces } from '../flow.js'
import { clearPoolSizeCache, ensurePool, landingTargetRefusal, measurePoolSizes, measurePoolStorage, prunePoolWorktrees } from '../worktrees.js'
import { log } from '../log.js'
import { syncFromUpstream } from '../upstream.js'
import { readScratchpad, saveScratchpad, setScratchpadPath } from '../scratchpad.js'
import { migrateProjectVcs } from '../vcsmigration.js'
import type { Api, ApiContext } from './support.js'

type ProjectMethod =
  | 'project.list' | 'project.add' | 'project.relocate' | 'project.inspect' | 'project.workspaceRoot' | 'project.docTemplates'
  | 'project.create' | 'project.cloneReadiness' | 'project.clone' | 'project.makeForkHome' | 'project.syncUpstream' | 'project.reload' | 'project.migrateVcs' | 'project.reorder' | 'project.archive' | 'project.unarchive' | 'project.rename' | 'project.delete' | 'project.listArchived' | 'project.writeConfig' | 'project.flow' | 'project.poolSizes' | 'project.poolStorage'
  | 'project.proposeChecks' | 'project.setChecks' | 'project.setPostLanding' | 'project.setPolicy' | 'project.pruneWorktrees'
  | 'scratchpad.get' | 'scratchpad.save' | 'scratchpad.setPath'

/** Idle managed worktrees go with an archived or deleted project; one with work in it is kept. */
async function pruneManagedPool(project: Project, why: 'archive' | 'delete'): Promise<void> {
  if (project.config.workspaces?.location !== 'managed' || !projectUsesGitBranches(project)) return
  try {
    const result = await prunePoolWorktrees(project)
    if (result.kept.length > 0) log.info(`${project.name}: kept ${result.kept.length} worktree(s) during ${why}`)
  } catch (err) {
    log.warn(`${project.name}: could not clean managed worktrees during ${why}:`, err)
  }
}

export async function applyProjectPolicy(id: string, patch: ProjectPolicyPatch): Promise<Project> {
  // ⛔ Here rather than in `setProjectPolicy`, which is synchronous: asking git is not. A target
  // that names no branch is refused before anything is written (t907).
  const before = requireProject(id)
  if (patch.landingTarget !== undefined && patch.landingTarget.trim() && projectUsesGitBranches(before)) {
    const refusal = await landingTargetRefusal(before.root, patch.landingTarget.trim())
    if (refusal) throw new Error(refusal)
  }
  const project = setProjectPolicy(id, patch)
  if (patch.poolSize !== undefined) {
    try {
      const members = await ensurePool(project)
      clearPoolSizeCache(id)
      log.info(`${project.name}: workspace pool is now ${members.length} member(s)`)
    } catch (err) {
      log.error(`could not resize the workspace pool for ${project.name}:`, err)
    }
  }
  return project
}

export function apiProjects(_ctx: ApiContext): Pick<Api, ProjectMethod> {
  return {
    'project.list': () => listProjects(),
    'project.add': (p) => addProject(p),
    'project.relocate': (p) => relocateProject(p.id, p.root),
    'project.inspect': (p) => inspectProjectDirectory(p),
    'project.workspaceRoot': (p) => workspaceRootReport(p.root, p.workspaceRoot, undefined, p.workspaceLocation),
    'project.docTemplates': (p) => ({ docs: proposeProjectDocs(p) }),
    'project.create': (p) => createProject(p),
    'project.cloneReadiness': () => cloneReadiness(),
    'project.clone': (p) => cloneProject(p),
    'project.makeForkHome': (p) => makeForkHome(p.id),
    'project.syncUpstream': (p) => syncFromUpstream(p.id),
    'project.reload': (p) => reloadProject(p.id),
    'project.migrateVcs': (p) =>
      migrateProjectVcs(p.id, p.to, {
        allowDirtyTrunk: p.allowDirtyTrunk,
        removeJjDir: p.removeJjDir
      }),
    'project.reorder': (p) => reorderProjects(p.ids),
    'project.listArchived': () => listArchivedProjects(),
    'project.archive': async (p) => {
      const project = requireProject(p.id)
      // ⛔ Before the prune: a refused archive must not have already taken the pool apart.
      const refusal = archiveRefusal(p.id)
      if (refusal) throw new Error(refusal)
      await pruneManagedPool(project, 'archive')
      return archiveProject(p.id)
    },
    'project.rename': (p) => renameProject(p.id, p.name),
    // ⛔ The same order as archive: refuse, then prune, then hide. Nothing in the repository is touched.
    'project.delete': async (p) => {
      const project = requireProject(p.id)
      const refusal = deleteRefusal(p.id)
      if (refusal) throw new Error(refusal)
      await pruneManagedPool(project, 'delete')
      deleteProject(p.id)
      return { ok: true as const }
    },
    'project.unarchive': (p) => unarchiveProject(p.id),
    'project.writeConfig': (p) => ({ path: writeStarterConfig(p.id) }),
    // ⛔ Resolved here, never in the renderer — see the method's note in protocol.ts.
    'project.flow': (p) => flowWorkspaces(p.projectId),
    'project.poolSizes': (p) => measurePoolSizes(requireProject(p.id)),
    'project.poolStorage': (p) => measurePoolStorage(requireProject(p.id), p.forceProbe),
    'project.proposeChecks': (p) => ({ checks: proposeChecks(requireProject(p.id).root) }),
    'project.setChecks': (p) => setProjectChecks(p.id, p.checks),
    'project.setPostLanding': (p) => setProjectPostLanding(p.id, p.commands),
    /**
     * ⛔ **The pool follows the policy here, not on some later dispatch.** `poolSize` is only a
     * number in `project.json` until `ensurePool` turns it into worktrees and a Resource capacity,
     * and until 2026-09-01 nothing did that when the operator changed it — `ensurePool` was reachable
     * only from `claimWorkspace` and from the loose-ends scan an Overview load runs. So the width the
     * operator had just chosen was true in the file and false in the Resources panel, for as long as
     * it took something unrelated to happen.
     *
     * ⚠️ **Not the fix for the hold that came with it** — `poolPressure` is. A task filed against a
     * pool that was full at its old size used to be held by a gate reading the stale capacity, and
     * the hold blocked the very dispatch that would have corrected it; that loop was cut by reading
     * the *configured* size in the gate (t91, `9278841`). This is the other half: making the setting
     * true when it is made, rather than when it is next needed.
     *
     * ⚠️ Best-effort, and deliberately unable to fail the setting. The operator's choice is written
     * either way; if git cannot create the worktree the capacity simply stays where it was, the next
     * `claimWorkspace` tries again, and the error is in the log rather than in a dialog over a
     * settings form.
     *
     * ⚠️ Narrowing takes effect here too, because `ensurePool` rebuilds the member list from
     * `1..poolSize`. ⛔ Nothing on disk is removed — deleting a worktree can destroy work — and a
     * claim already held on a member that is no longer one stays valid until its run ends.
     */
    'project.setPolicy': ({ id, ...patch }) => applyProjectPolicy(id, patch),
    // ⛔ Local only — see `project.setPolicy`'s note and `remote/policy.ts`. Removing worktrees
    // from disk is the confirmed destructive half of going trunk-only or shrinking a pool; a phone never does it.
    'project.pruneWorktrees': async (p) => prunePoolWorktrees(requireProject(p.id), { extrasOnly: p.extrasOnly }),
    'scratchpad.get': (p) => readScratchpad(p.projectId),
    'scratchpad.save': (p) => saveScratchpad(p.projectId, p.text, p.baseVersion),
    'scratchpad.setPath': (p) => setScratchpadPath(p.projectId, p.path),
  }
}
