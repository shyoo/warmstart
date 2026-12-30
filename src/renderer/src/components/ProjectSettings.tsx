import { useCallback, useEffect, useState } from 'react'
import {
  COMPLETION_LABELS,
  DEFAULT_FINISH_INSTRUCTION,
  DEFAULT_FLEET_COMPLETION,
  DEFAULT_FLEET_FINISH,
  DEFAULT_FLEET_SHARING,
  FINISH_ORDER,
  finishLabel,
  ORIENTATION_LABELS,
  ORIENTATION_READING_ORDER,
  projectCompletionChoice,
  projectFinishChoice,
  projectLandingTarget,
  projectSharingChoice,
  projectUsesGitBranches,
  SHARING_LABELS,
  verificationWarning,
  type CompletionModeChoice,
  type EpochBriefMode,
  type FinishPolicyChoice,
  type OrientationChoice,
  type Project as ProjectRecord,
  type ProjectEpochMode,
  type ProjectEpochPolicy,
  type ProjectPolicyPatch,
  type ResourceAvailability,
  type SessionSharingChoice,
  EPOCH_BRIEF_MODE_LABELS,
  FLEET_EPOCH_MODE_LABELS,
  WORKSPACE_MODE_LABELS,
  projectTrunkOnly,
  projectWorkspaceModeChoice,
  type WorkspaceMode,
  type DependencyStoreMode,
  type LoomFsConfig,
  type LoomFsMode,
  type LoomFsTrunkConfig,
  type PoolStorageReport
} from '@shared/tasks'
import { projectOrientationChoice, resolveCompletionMode, resolveFinishPolicy, resolveSessionSharing } from '@shared/policy'
import type { Settings } from '@shared/protocol'
import { rpc } from '../lib/daemon'
import {
  formatCowCapability,
  formatDependencyStoreStatus,
  formatLoomFsStatus,
  formatLoomFsTrunkStatus,
  formatPoolMemberSize
} from '../lib/format'
import { SettingButtonSelect, type SettingOption } from './SettingButtonSelect'
import { SettingRow, SettingSwitch } from './SettingRow'
import { deleteProject, toggleArchive } from './ProjectMenus'
import { formatMigrationSummary, migrationTargetVcs, VcsMigrationModal } from './VcsMigrationModal'
import { errorMessage } from '@shared/errors.js'
import { confirmAction } from '../lib/confirmation'

/**
 * Everything about one project that is a *setting* rather than a task.
 *
 * ⛔ **What the project is comes first, then the policy it sets, then the commands that verify it.**
 * Until 2026-08-31 this page opened with Verification — a list of shell commands — and the project's
 * own identity was three panels down inside the fleet-wide project table, which also dragged in
 * every other project's row and the whole fleet's resource list. A page called *Project settings*
 * that showed other projects' rows was answering a question nobody on it had asked.
 *
 * ⛔ **Every tier that resolves as *task → project → fleet* is settable here.** It was readable and
 * unsettable before: `resolveFinishPolicy`, `resolveSessionSharing` and `resolveCompletionMode` have
 * always consulted the project, the task pane has always offered `inherit (…)`, and the middle tier
 * of all three could only be reached by hand-editing committed JSON. Writing it goes through
 * `project.setPolicy`, which patches the same keys in the same spellings that `project.json` already
 * uses — a project configured from here and one configured in an editor are the same file.
 */
export function ProjectSettings({
  project,
  resources,
  refreshProjects,
  initialPoolStorage
}: {
  project: ProjectRecord
  resources: ResourceAvailability[]
  refreshProjects: () => Promise<void>
  initialPoolStorage?: PoolStorageReport | null
}): React.JSX.Element {
  const [settings, setSettings] = useState<Settings | null>(null)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    // ⚠️ Read for one reason: to name what `inherit` currently means. A project page that says
    // "inherit" without saying *inherit what* makes somebody open a second page to find out.
    void rpc('settings.get')
      .then(setSettings)
      .catch(() => setSettings(null))
  }, [])

  const fleetFinish = settings?.finishPolicy ?? DEFAULT_FLEET_FINISH
  const fleetSharing = settings?.sessionSharing ?? DEFAULT_FLEET_SHARING

  const setPolicy = useCallback(
    async (patch: ProjectPolicyPatch): Promise<void> => {
      setError(null)
      try {
        await rpc('project.setPolicy', { id: project.id, ...patch })
        await refreshProjects()
      } catch (err) {
        setError(errorMessage(err))
        throw err
      }
    },
    [project.id, refreshProjects]
  )

  return (
    <div className="stack">
      <ProjectIdentity
        project={project}
        resources={resources}
        refreshProjects={refreshProjects}
        fleetFinish={fleetFinish}
      />
      {error && <div className="alert">{error}</div>}
      <PolicyPanel
        project={project}
        fleetFinish={fleetFinish}
        fleetSharing={fleetSharing}
        setPolicy={setPolicy}
        refreshProjects={refreshProjects}
        initialPoolStorage={initialPoolStorage}
      />
      <RemoteProjectAccess project={project} />
      <EpochRolloutPanel project={project} settings={settings} setPolicy={setPolicy} />
      <ColdStartPanel project={project} setPolicy={setPolicy} />
      <ChecksPanel project={project} fleetFinish={fleetFinish} />
      <PostLandingPanel project={project} />
      <ProjectResources project={project} resources={resources} />
    </div>
  )
}

/** Machine-local remote exposure; deliberately not part of the committed project policy. */
function RemoteProjectAccess({ project }: { project: ProjectRecord }): React.JSX.Element {
  const [enabled, setEnabled] = useState(false)
  const [global, setGlobal] = useState(false)
  useEffect(() => {
    void rpc('remote.status')
      .then((s) => {
        setGlobal(Boolean(s?.enabled))
        setEnabled(s?.projects?.find((p) => p.id === project.id)?.enabled ?? false)
      })
      .catch(() => undefined)
  }, [project.id])
  return <div className="panel"><header className="panel-head"><div><h2>Remote access</h2><p className="panel-sub">This is stored on this machine, never in project.json. A phone can reach this project only when remote access is on globally and enabled here.</p></div></header><div className="setting-list"><SettingRow title="Allow paired phones" description={global ? (enabled ? 'This project is reachable by paired phones.' : 'Remote access is on, but this project is not reachable.') : 'Remote access is off globally, so this project is not reachable.'} control={<SettingSwitch label="Allow paired phones for this project" on={enabled} busy={false} onToggle={() => void rpc('remote.setProject', { projectId: project.id, enabled: !enabled }).then((s) => setEnabled(s?.projects?.find((p) => p.id === project.id)?.enabled ?? false)).catch(() => undefined)} />}/></div></div>
}

/**
 * What this project *is*: where it lives, whether it has a repo, where its policy was read from, and
 * what that policy currently resolves to.
 *
 * ⚠️ The two actions belong here rather than under the settings they affect. `Reload` re-reads the
 * committed file — the answer to *somebody else changed project.json* — and `Write config` creates
 * the file the rest of this page writes into. Both are about the file, not about one setting in it.
 */
function ProjectIdentity({
  project,
  resources,
  refreshProjects,
  fleetFinish
}: {
  project: ProjectRecord
  resources: ResourceAvailability[]
  refreshProjects: () => Promise<void>
  fleetFinish: Settings['finishPolicy']
}): React.JSX.Element {
  const [busy, setBusy] = useState(false)
  const pool = resources.find((r) => r.resource.id === `workspace:${project.id}`)
  const landing = resolveFinishPolicy(null, project, fleetFinish)
  const [archiveNote, setArchiveNote] = useState<string | null>(null)

  // ⛔ The same handler the sidebar's right-click menu calls, so the two cannot ask different
  // questions. The daemon refuses while a task can still run, and that refusal is shown here as is.
  const archive = async (): Promise<void> => {
    setBusy(true)
    setArchiveNote(null)
    try {
      if (await toggleArchive(project)) await refreshProjects()
    } catch (err) {
      setArchiveNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const act = async (call: () => Promise<unknown>): Promise<void> => {
    setBusy(true)
    try {
      await call()
      await refreshProjects()
    } finally {
      setBusy(false)
    }
  }

  // ⛔ The sidebar's menu asks the same question through the same helper (t906), so the two entry
  // points cannot describe a delete differently. After it the route has no project and says so.
  const remove = async (): Promise<void> => {
    setBusy(true)
    setArchiveNote(null)
    try {
      if (await deleteProject(project)) await refreshProjects()
    } catch (err) {
      setArchiveNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const [renaming, setRenaming] = useState(false)
  const [nameDraft, setNameDraft] = useState(project.name)
  const [migrating, setMigrating] = useState(false)
  const [migrationNote, setMigrationNote] = useState<string | null>(null)
  const migrationTarget = migrationTargetVcs(project.vcs)
  useEffect(() => {
    setMigrating(false)
    setMigrationNote(null)
  }, [project.id])
  const rename = async (): Promise<void> => {
    const next = nameDraft.trim()
    if (!next || next === project.name) return setRenaming(false)
    setBusy(true)
    setArchiveNote(null)
    try {
      await rpc('project.rename', { id: project.id, name: next })
      await refreshProjects()
      setRenaming(false)
    } catch (err) {
      setArchiveNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="panel">
      <header className="panel-head">
        <div>
          <h2>Project settings</h2>
          <p className="panel-sub">
            A directory plus policy. Branching and parallel workspaces are capabilities a project
            declares, not assumptions this app makes.
          </p>
        </div>
        <div className="tbl-actions">
          <button
            className="btn btn--ghost"
            disabled={busy}
            title="Re-read .warmstart/project.json from disk."
            onClick={() => void act(() => rpc('project.reload', { id: project.id }))}
          >
            Reload
          </button>
          {migrationTarget !== null && (
            <button
              type="button"
              className="btn btn--ghost"
              disabled={busy}
              title="Switch this project locally between git and colocated jj."
              onClick={() => {
                setMigrationNote(null)
                setMigrating(true)
              }}
            >
              Change version control…
            </button>
          )}
          {!project.configPath && (
            <button
              className="btn btn--ghost"
              disabled={busy}
              title="Write a starter .warmstart/project.json into the repository."
              onClick={() => void act(() => rpc('project.writeConfig', { id: project.id }))}
            >
              Write config
            </button>
          )}
          <button
            className="btn btn--ghost"
            disabled={busy}
            title={
              project.archivedAt !== null
                ? 'List this project as active again.'
                : 'Hide this project from the active list. Refused while a task can still run.'
            }
            onClick={() => void archive()}
          >
            {project.archivedAt !== null ? 'Unarchive' : 'Archive…'}
          </button>
          <button
            className="btn btn--ghost"
            disabled={busy}
            title="Change the name this install shows. project.json is not touched."
            onClick={() => {
              setNameDraft(project.name)
              setRenaming(true)
            }}
          >
            Rename…
          </button>
          <button
            className="btn btn--ghost btn--danger"
            disabled={busy}
            title="Remove this project from Warmstart. Nothing on disk is deleted and its history is kept; adding the folder again brings it back. Refused while a task can still run."
            onClick={() => void remove()}
          >
            Delete…
          </button>
        </div>
      </header>
      {renaming && (
        <form
          className="project-rename"
          onSubmit={(e) => {
            e.preventDefault()
            void rename()
          }}
        >
          <input
            aria-label="Project name"
            value={nameDraft}
            maxLength={200}
            disabled={busy}
            autoFocus
            onChange={(e) => setNameDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault()
                setRenaming(false)
              }
            }}
          />
          <button type="submit" className="btn btn--primary" disabled={busy}>
            Save
          </button>
          <button type="button" className="btn btn--ghost" disabled={busy} onClick={() => setRenaming(false)}>
            Cancel
          </button>
        </form>
      )}
      {archiveNote && <div className="alert">{archiveNote}</div>}
      {migrationNote && <p className="note">{migrationNote}</p>}

      <table className="tbl">
        <thead>
          <tr>
            <th>Project</th>
            <th>VCS</th>
            <th>Config</th>
            <th>Landing</th>
            <th>Workspaces</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td>
              <span className="tbl-strong">{project.name}</span>
              <div className="tbl-path mono" title={project.root}>
                {project.root}
              </div>
            </td>
            <td className="dim">{project.vcs}</td>
            <td>
              {project.configPath ? (
                <>
                  <span className="ok">committed</span>
                  <div className="tbl-path mono" title={project.configPath}>
                    {project.configPath}
                  </div>
                </>
              ) : (
                <>
                  <span className="dim">defaults</span>
                  <div className="tbl-path">nothing committed — this project runs on fleet defaults</div>
                </>
              )}
            </td>
            <td className="dim">
              {finishLabel(landing.policy, projectLandingTarget(project))}
              {landing.source !== 'project' && (
                <div className="tbl-path">inherited from the {landing.source}</div>
              )}
            </td>
            <td className="num">
              {pool ? `${pool.free}/${pool.resource.capacity} free` : 'not created yet'}
            </td>
          </tr>
        </tbody>
      </table>

      {!project.configPath && (
        <p className="note">
          ⚠️ Changing anything below <strong>creates</strong>{' '}
          <span className="mono">.warmstart/project.json</span> in this repository — the
          file is committed, so the policy travels with the repo rather than living in this install.
        </p>
      )}
      {migrating && (
        <VcsMigrationModal
          project={project}
          onClose={() => setMigrating(false)}
          onMigrated={async (result) => {
            await refreshProjects()
            setMigrating(false)
            setMigrationNote(formatMigrationSummary(result))
          }}
        />
      )}
    </div>
  )
}

/**
 * The middle tier: what this project decides, for every task in it that has not decided otherwise.
 *
 * ⛔ **`inherit` is an option, not the absence of one.** A project that deliberately follows the
 * fleet and one nobody has ever configured are the same to a resolver and different to a person, and
 * only the first should survive the fleet default changing later. Each row therefore says what the
 * value resolves to *and where that came from*, so nothing here is a setting whose origin is
 * invisible.
 */
function PolicyPanel({
  project,
  fleetFinish,
  fleetSharing,
  setPolicy,
  refreshProjects,
  initialPoolStorage
}: {
  project: ProjectRecord
  fleetFinish: Settings['finishPolicy']
  fleetSharing: Settings['sessionSharing']
  setPolicy: (patch: ProjectPolicyPatch) => Promise<void>
  refreshProjects: () => Promise<void>
  initialPoolStorage?: PoolStorageReport | null
}): React.JSX.Element {
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string | null>(null)

  const trunkOnly = projectTrunkOnly(project)
  const hasBranches = projectUsesGitBranches(project)
  const [poolStorage, setPoolStorage] = useState<PoolStorageReport | null>(initialPoolStorage ?? null)
  const [probingStorage, setProbingStorage] = useState(false)
  const [nowMs, setNowMs] = useState(() => Date.now())

  useEffect(() => {
    if (initialPoolStorage !== undefined) setPoolStorage(initialPoolStorage)
  }, [initialPoolStorage])

  const storedDep = project.config.workspaces?.dependencyStore ?? null
  const storedDepKey = JSON.stringify(storedDep)
  const storedCow = project.config.workspaces?.cow ?? null
  const storedCowKey = JSON.stringify(storedCow)
  const storedLoomFs = project.config.workspaces?.loomfs ?? null
  const storedLoomFsKey = JSON.stringify(storedLoomFs)

  const [depModeDraft, setDepModeDraft] = useState<DependencyStoreMode | 'off'>(storedDep?.mode ?? 'off')
  const [depCmdDraft, setDepCmdDraft] = useState(storedDep?.installCommand ?? '')
  const [depLockDraft, setDepLockDraft] = useState((storedDep?.lockfiles ?? []).join(', '))

  useEffect(() => {
    setDepModeDraft(storedDep?.mode ?? 'off')
    setDepCmdDraft(storedDep?.installCommand ?? '')
    setDepLockDraft((storedDep?.lockfiles ?? []).join(', '))
    // eslint-disable-next-line react-hooks/exhaustive-deps -- keyed by serialized config so unchanged refreshes keep edits
  }, [project.id, storedDepKey])

  const reloadStorage = useCallback(
    async (forceProbe = false): Promise<PoolStorageReport | null> => {
      if (trunkOnly || !hasBranches) {
        setPoolStorage(null)
        return null
      }
      if (forceProbe) setProbingStorage(true)
      try {
        const report = await rpc(
          'project.poolStorage',
          forceProbe ? { id: project.id, forceProbe: true } : { id: project.id }
        )
        setPoolStorage(report)
        setNowMs(Date.now())
        return report
      } catch {
        if (!forceProbe) setPoolStorage(null)
        return null
      } finally {
        if (forceProbe) setProbingStorage(false)
      }
    },
    [hasBranches, project.id, trunkOnly]
  )

  useEffect(() => {
    if (trunkOnly || !hasBranches) {
      setPoolStorage(null)
      return
    }
    let cancelled = false
    void rpc('project.poolStorage', { id: project.id })
      .then((report) => {
        if (!cancelled) {
          setPoolStorage(report)
          setNowMs(Date.now())
        }
      })
      .catch(() => {
        if (!cancelled) setPoolStorage(null)
      })
    return () => {
      cancelled = true
    }
  }, [
    project.id,
    project.vcs,
    hasBranches,
    project.config.workspaces?.poolSize,
    storedDepKey,
    storedCowKey,
    storedLoomFsKey,
    trunkOnly
  ])

  useEffect(() => {
    if (!poolStorage) return
    const timer = setInterval(() => setNowMs(Date.now()), 60_000)
    return () => clearInterval(timer)
  }, [poolStorage])

  const apply = (patch: ProjectPolicyPatch): void => {
    setBusy(true)
    void setPolicy(patch)
      .then(() => reloadStorage())
      .catch(() => undefined)
      .finally(() => setBusy(false))
  }

  // ⚠️ What switching back restores. The operator's old pool size is a decision worth keeping
  // across a trunk-only interval; the default is only for projects that never had one.
  const [lastPool, setLastPool] = useState(3)
  useEffect(() => {
    const size = project.config.workspaces?.poolSize
    if (size) setLastPool(size)
  }, [project.config.workspaces?.poolSize])

  const formatPruneNote = (
    pruned: { removed: string[]; kept: Array<{ path: string; reason: string }> },
    emptyNote: string,
    removedSuffix = ''
  ): string => {
    const kept = pruned.kept.map((k) => `${k.path}: ${k.reason}`).join('; ')
    if (pruned.removed.length > 0) {
      return (
        `Removed ${pruned.removed.length} worktree${pruned.removed.length === 1 ? '' : 's'}` +
        (kept ? ` — kept ${kept}` : removedSuffix)
      )
    }
    return kept ? `Nothing removed — kept ${kept}` : emptyNote
  }

  /**
   * Remove idle workslots numbered above the configured pool size after confirmation. Kept busy
   * slots remain untouched until their claims release; branches and stashes are never deleted.
   */
  const pruneExtraWorkslots = async (extraCount?: number): Promise<void> => {
    if (busy || !hasBranches || trunkOnly) return
    const countLabel =
      extraCount && extraCount > 0
        ? `${extraCount} retired extra workslot${extraCount === 1 ? '' : 's'} left over from a larger pool`
        : 'any retired extra workslots numbered above the current pool size'
    if (
      !(await confirmAction(
        `Remove ${countLabel} from disk? Busy slots are kept, and task branches and stashes are never deleted.`,
        'Remove extra workslots'
      ))
    )
      return
    setBusy(true)
    setNote(null)
    try {
      const pruned = await rpc('project.pruneWorktrees', { id: project.id, extrasOnly: true })
      setNote(formatPruneNote(pruned, 'No extra workslots to remove.'))
      await reloadStorage()
      await refreshProjects()
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const updatePoolSize = async (next: number): Promise<void> => {
    const prev = project.config.workspaces?.poolSize ?? 3
    if (!Number.isFinite(next) || next === prev || busy || !hasBranches) return
    setLastPool(next)
    setBusy(true)
    let report: PoolStorageReport | null = null
    let saved = false
    try {
      await setPolicy({ poolSize: next })
      saved = true
      report = await reloadStorage()
    } catch {
      // `setPolicy` reports its own error banner
    } finally {
      setBusy(false)
    }
    const extraCount = report?.extraMembers?.length ?? 0
    if (saved && next < prev && next >= 1 && extraCount > 0) {
      await pruneExtraWorkslots(extraCount)
    }
  }

  /**
   * Flip the workspace topology. Going trunk-only couples the default workspace to the trunk —
   * a pool of zero with a worktree default would hold every new task — and then removes the idle
   * worktree directories, with confirmation. Coming back restores the old pool size and leaves the
   * default workspace as it is.
   */
  const switchTopology = async (toTrunkOnly: boolean): Promise<void> => {
    if (toTrunkOnly === trunkOnly || busy || !hasBranches) return
    if (!toTrunkOnly) {
      apply({ poolSize: Math.min(32, Math.max(1, Math.trunc(lastPool) || 3)) })
      return
    }
    if (
      !(await confirmAction(
        'Run this project trunk-only? Every task will take the trunk lease and run serially in ' +
          'the checkout itself — no parallel worktrees, no task branches. Idle worktree ' +
          'directories are removed from disk (work in flight is kept, and branches and stashes ' +
          'are never deleted). New tasks will default to the trunk.',
        'Run trunk-only'
      ))
    )
      return
    setBusy(true)
    setNote(null)
    void (async () => {
      try {
        await setPolicy({ poolSize: 0, workspaceMode: 'trunk' })
      } catch {
        // `setPolicy` already reports its own failure in the alert above; a failed save means the
        // topology never changed, so there is nothing to prune.
        setBusy(false)
        return
      }
      try {
        const pruned = await rpc('project.pruneWorktrees', { id: project.id })
        setNote(formatPruneNote(pruned, 'The pool is gone.', ' — the pool is gone.'))
        await refreshProjects()
      } catch (err) {
        // The setting itself landed; only the disk cleanup failed, so say exactly that.
        setNote(`Trunk-only is saved, but removing worktrees failed: ${errorMessage(err)}`)
      } finally {
        setBusy(false)
      }
    })()
  }

  const makeForkHome = async (): Promise<void> => {
    if (!(await confirmAction(
      `Make ${project.config.landing?.pushRemote ?? 'the fork'} this project’s origin, and today’s origin its upstream?`,
      'Make my fork home', false
    ))) return
    setBusy(true)
    setNote(null)
    try {
      const result = await rpc('project.makeForkHome', { id: project.id })
      setNote(
        `origin is now ${result.fork}; upstream is ${result.upstream}.` +
          (result.warnings.length > 0 ? ` ${result.warnings.join(' ')}` : '')
      )
      await refreshProjects()
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const finishChoice = projectFinishChoice(project)
  const resolvedFinish = resolveFinishPolicy(null, project, fleetFinish)
  const sharingChoice = projectSharingChoice(project)
  const resolvedSharing = resolveSessionSharing(null, project, fleetSharing)
  const completionChoice = projectCompletionChoice(project)
  const resolvedCompletion = resolveCompletionMode(null, project, DEFAULT_FLEET_COMPLETION)

  const target = projectLandingTarget(project)
  const finishOptions: SettingOption[] = [
    { value: 'inherit', label: `inherit (${finishLabel(fleetFinish, target)})` },
    ...FINISH_ORDER.map((p) => ({ value: p, label: finishLabel(p, target) }))
  ]

  const parseCsv = (raw: string): string[] =>
    raw
      .split(',')
      .map((entry) => entry.trim())
      .filter(Boolean)

  const cowEnabled = storedCow?.enabled === true
  const cowSeedPaths = storedCow?.seedPaths ?? []
  const loomfsEnabled = storedLoomFs?.enabled === true
  const loomfsMode: LoomFsMode = storedLoomFs?.mode === 'slot' ? 'slot' : 'pool'
  const loomfsFsmonitor = storedLoomFs?.fsmonitor === true
  const loomfsPassthroughDirs = storedLoomFs?.passthroughDirs ?? []
  const loomfsReadonlyGlobs = storedLoomFs?.readonlyGlobs ?? []
  const storedLoomFsTrunk = storedLoomFs?.trunk
  const loomfsTrunkEnabled = storedLoomFsTrunk?.enabled === true
  const loomfsTrunkWorkspaceName = storedLoomFsTrunk?.workspaceName ?? ''
  const loomfsTrunkPassthroughDirs = storedLoomFsTrunk?.passthroughDirs ?? []
  const loomfsTrunkSnapshotExcludes = storedLoomFsTrunk?.snapshotExcludes ?? []
  const loomfsTrunkReadonlyGlobs = storedLoomFsTrunk?.readonlyGlobs ?? []
  const poolMembers = poolStorage?.members ?? []
  const extraPoolMembers = poolStorage?.extraMembers ?? []

  const saveLoomFs = (
    patch: Partial<LoomFsConfig>,
    trunkPatch?: Partial<LoomFsTrunkConfig>
  ): void => {
    const enabled = patch.enabled ?? loomfsEnabled
    if (!enabled) {
      apply({ loomfs: null })
      return
    }
    const mode = patch.mode ?? loomfsMode
    const fsmonitor = patch.fsmonitor ?? loomfsFsmonitor
    const passthroughDirs = patch.passthroughDirs ?? loomfsPassthroughDirs
    const readonlyGlobs = patch.readonlyGlobs ?? loomfsReadonlyGlobs
    const cliPath = patch.cliPath ?? storedLoomFs?.cliPath
    const endpoint = patch.endpoint ?? storedLoomFs?.endpoint

    const next: LoomFsConfig = {
      enabled: true,
      mode,
      ...(cliPath ? { cliPath } : {}),
      ...(endpoint ? { endpoint } : {}),
      ...(passthroughDirs.length > 0 ? { passthroughDirs } : {}),
      ...(readonlyGlobs.length > 0 ? { readonlyGlobs } : {}),
      ...(fsmonitor ? { fsmonitor: true } : {})
    }

    const baseTrunk = patch.trunk ?? storedLoomFsTrunk
    if (baseTrunk || trunkPatch) {
      const mergedTrunk: LoomFsTrunkConfig = {
        enabled: trunkPatch?.enabled ?? baseTrunk?.enabled ?? false,
        ...(trunkPatch?.workspaceName !== undefined
          ? trunkPatch.workspaceName.trim()
            ? { workspaceName: trunkPatch.workspaceName.trim() }
            : {}
          : baseTrunk?.workspaceName?.trim()
            ? { workspaceName: baseTrunk.workspaceName.trim() }
            : {})
      }
      const trunkPassthrough =
        trunkPatch?.passthroughDirs ?? baseTrunk?.passthroughDirs ?? []
      if (trunkPassthrough.length > 0) {
        mergedTrunk.passthroughDirs = trunkPassthrough
      }
      const trunkReadonly = trunkPatch?.readonlyGlobs ?? baseTrunk?.readonlyGlobs ?? []
      if (trunkReadonly.length > 0) {
        mergedTrunk.readonlyGlobs = trunkReadonly
      }
      const trunkExcludes =
        trunkPatch?.snapshotExcludes ?? baseTrunk?.snapshotExcludes ?? []
      if (trunkExcludes.length > 0) {
        mergedTrunk.snapshotExcludes = trunkExcludes
      }
      next.trunk = mergedTrunk
    }

    apply({ loomfs: next })
  }

  const saveDependencyStore = (mode: DependencyStoreMode, rawCmd: string, rawLocks: string): void => {
    const installCommand = rawCmd.trim()
    const lockfiles = parseCsv(rawLocks)
    if (mode === 'hook' && !installCommand) return
    apply({
      dependencyStore: {
        mode,
        ...(installCommand ? { installCommand } : {}),
        ...(lockfiles.length > 0 ? { lockfiles } : {})
      }
    })
  }

  const depCmdClean = depCmdDraft.trim()
  const depLocksNormalized = parseCsv(depLockDraft).join(', ')
  const savedLocksNormalized = (storedDep?.lockfiles ?? []).join(', ')
  const depHookMissingCmd = depModeDraft === 'hook' && !depCmdClean
  const depCmdDirty =
    depModeDraft !== 'off' &&
    !depHookMissingCmd &&
    (depCmdClean !== (storedDep?.installCommand ?? '') || depModeDraft !== (storedDep?.mode ?? 'off'))
  const depLockDirty =
    depModeDraft !== 'off' &&
    !depHookMissingCmd &&
    (depLocksNormalized !== savedLocksNormalized || depModeDraft !== (storedDep?.mode ?? 'off'))

  return (
    <div className="panel">
      <header className="panel-head">
        <div>
          <h2>Policy</h2>
          <p className="panel-sub">
            Defaults for this project&rsquo;s tasks. A task may override them; <em>inherit</em> follows
            the fleet setting.
          </p>
        </div>
      </header>

      <div className="setting-list">
        <SettingRow
          title="Finish policy"
          description={`${finishLabel(resolvedFinish.policy, target)} — from the ${resolvedFinish.source}. Work that cannot land stays in Loose ends.`}
          control={
            <SettingButtonSelect
              className="finish-picker setting-row-control-select"
              value={finishChoice}
              options={finishOptions}
              disabled={busy}
              ariaLabel="Project finish policy"
              title="What happens to a task's work in this project when it is done."
              onChange={(val) => apply({ finish: val as FinishPolicyChoice })}
            />
          }
        />

        <TextPolicyRow
          title="Landing target"
          value={target}
          placeholder="main"
          disabled={busy}
          ariaLabel="Landing target branch"
          onSave={(val) => apply({ landingTarget: val })}
          description={`The branch or bookmark new tasks start from and land onto, as the repository names it${project.config.landing?.upstreamRemote ? ` — your fork’s branch, which is also the base a Propose upstream pull request targets on ${project.config.landing.upstreamRemote}` : ''}. It must exist here or on origin; existing branches do not move.`}
        />

        {/* ⛔ t903: with the fork home, origin is the operator's own and the original is reached
            only by Propose upstream on a task — so there is no push remote left to choose. */}
        {project.config.landing?.upstreamRemote ? (
          <SettingRow
            title="Upstream"
            description={`Your fork is origin and the original is ${project.config.landing.upstreamRemote}. Tasks land into your fork; a pull request on the original opens only when you press Propose upstream on a task, after you have seen what it sends.`}
            control={<span className="mono">{project.config.landing.upstreamRemote}</span>}
          />
        ) : (
          <TextPolicyRow
            title="Push remote"
            value={project.config.landing?.pushRemote ?? ''}
            placeholder="origin"
            disabled={busy}
            ariaLabel="Pull request push remote"
            onSave={(val) => apply({ pushRemote: val })}
            description={
              project.config.landing?.pushRemote
                ? `Pull requests push to ${project.config.landing.pushRemote} and open on origin; task branches are named warmstart/t<n>, with nothing from the prompt. Warmstart opens none on a repository you do not maintain.`
                : 'Pull requests push to origin. Name a fork’s remote to push there and open the pull request on origin instead.'
            }
          />
        )}
        {/* ⛔ t907: what is the fork's own, and the way upstream's new commits reach the fork's home. */}
        {hasBranches && project.config.landing?.upstreamRemote && (
          <>
            <TextPolicyRow
              title="Fork-only paths"
              value={(project.config.landing.forkOnly ?? []).join('\n')}
              placeholder={'AGENTS.md\nHANDOFF.md\nfork/**'}
              multiline
              disabled={busy}
              ariaLabel="Fork-only paths"
              onSave={(val) => apply({ forkOnly: val.split(/[\n,]/).map((p) => p.trim()).filter(Boolean) })}
              description={`One per line, relative to the repository root; * stays within a folder and ** crosses folders. Propose upstream leaves these files out of what it sends to ${project.config.landing.upstreamRemote} — a commit touching only these is not sent at all. Whole files only: a fork-local block inside a shared file such as .gitignore still travels.`}
            />
            <SettingRow
              title="Sync from upstream"
              description={`Merge ${project.config.landing.upstreamRemote}/${target} into ${target} in this checkout — never a rebase, so your fork’s own commits stay as published. The checkout must be on ${target} and clean; a conflict aborts and changes nothing. ${resolvedFinish.policy === 'commit-and-push' ? `Pushed to origin afterwards, as this project’s finish policy pushes.` : 'Not pushed: this project’s finish policy does not push, so push it yourself when you want the fork updated.'}`}
              control={
                <button
                  type="button"
                  className="btn"
                  disabled={busy}
                  onClick={() => {
                    setBusy(true)
                    setNote(null)
                    void rpc('project.syncUpstream', { id: project.id })
                      .then((result) =>
                        setNote(
                          result.incoming === 0
                            ? `${result.into} already has everything on ${result.from}.`
                            : `Merged ${result.incoming} commit${result.incoming === 1 ? '' : 's'} from ${result.from} into ${result.into}` +
                                `${result.fastForward ? ' (fast-forward)' : ''}, now ${result.head.slice(0, 8)}` +
                                (result.pushed ? ', and pushed to origin.' : ' — local only, not pushed.')
                        )
                      )
                      .catch((err: unknown) => setNote(errorMessage(err)))
                      .finally(() => setBusy(false))
                  }}
                >
                  Sync from upstream
                </button>
              }
            />
          </>
        )}
        {hasBranches && !project.config.landing?.upstreamRemote && project.config.landing?.pushRemote && (
          <SettingRow
            title="Make my fork home"
            description={`Rename the remotes so ${project.config.landing.pushRemote} becomes origin and today’s origin becomes upstream. Tasks then land into your fork, and the original is reached only by Propose upstream on a task. Remote renames only — no branch or commit is touched.`}
            control={
              <button
                type="button"
                className="btn"
                disabled={busy}
                onClick={() => void makeForkHome()}
              >
                Make my fork home
              </button>
            }
          />
        )}

        {resolvedFinish.policy === 'custom' && (
          <TextPolicyRow
            title="Custom finish instruction"
            value={project.config.landing?.finishInstruction ?? ''}
            placeholder={DEFAULT_FINISH_INSTRUCTION}
            multiline
            disabled={busy}
            ariaLabel="Custom finish instruction"
            onSave={(val) => apply({ finishInstruction: val })}
            description={
              project.config.landing?.finishInstruction
                ? 'The instruction sent to the agent when it finishes.'
                : 'Empty uses the default instruction.'
            }
          />
        )}

        <SettingRow
          title="Session sharing"
          description={`${SHARING_LABELS[resolvedSharing.sharing]} — from the ${resolvedSharing.source}. Reused context is visible to the task.`}
          control={
            <SettingButtonSelect
              className="finish-picker setting-row-control-select"
              value={sharingChoice}
              options={[
                { value: 'inherit', label: `inherit (${SHARING_LABELS[fleetSharing]})` },
                { value: 'on', label: SHARING_LABELS.on },
                { value: 'off', label: SHARING_LABELS.off }
              ]}
              disabled={busy}
              ariaLabel="Project session sharing"
              title="May a task in this project join a conversation another task here already has open?"
              onChange={(val) => apply({ sessionShare: val as SessionSharingChoice })}
            />
          }
        />

        <SettingRow
          title="Completion mode"
          description={`${COMPLETION_LABELS[resolvedCompletion.mode]} — from the ${resolvedCompletion.source}. Tasks still ask when they need direction.`}
          control={
            <SettingButtonSelect
              className="finish-picker setting-row-control-select"
              value={completionChoice}
              options={[
                { value: 'inherit', label: `inherit (${COMPLETION_LABELS[DEFAULT_FLEET_COMPLETION]})` },
                { value: 'autonomous', label: COMPLETION_LABELS.autonomous },
                { value: 'checkpointed', label: COMPLETION_LABELS.checkpointed }
              ]}
              disabled={busy}
              ariaLabel="Project completion mode"
              title="How far an agent working in this project goes before it stops."
              onChange={(val) => apply({ completion: val as CompletionModeChoice })}
            />
          }
        />

        <SettingRow
          title="Auto-resume after quota comes back"
          description={
            project.config.quota?.autoResume === false
              ? 'Off — a task that runs out of quota rests with you, and nothing restarts it when the window reopens.'
              : 'On — a task that runs out of quota waits for the window to reopen and carries on by itself.'
          }
          control={
            <SettingSwitch
              label="Auto-resume after quota comes back"
              on={project.config.quota?.autoResume !== false}
              busy={busy}
              onToggle={() => apply({ quotaAutoResume: project.config.quota?.autoResume === false })}
            />
          }
        />

        {hasBranches && (
          <SettingRow
            title="Default workspace"
            description={
              projectWorkspaceModeChoice(project) === 'trunk' ? (
                <>
                  New tasks work <strong>in the project checkout itself</strong> and commit straight
                  onto <code>{projectLandingTarget(project)}</code>. One trunk task runs at a
                  time; worktree landings into the trunk queue until it is free. A task can still be
                  filed into a worktree.
                </>
              ) : (
                <>
                  New tasks work in a pooled worktree on a branch of their own, and the finish policy
                  lands it. A task can still be filed into the trunk for trunk work, like pulling and
                  resolving a conflict.
                </>
              )
            }
            control={
              <SettingButtonSelect
                className="finish-picker setting-row-control-select"
                value={projectWorkspaceModeChoice(project)}
                options={[
                  { value: 'worktree', label: WORKSPACE_MODE_LABELS.worktree },
                  { value: 'trunk', label: WORKSPACE_MODE_LABELS.trunk }
                ]}
                disabled={busy}
                ariaLabel="Default workspace mode"
                title="Where a task filed into this project works unless it says otherwise."
                onChange={(val) => apply({ workspaceMode: val as WorkspaceMode })}
              />
            }
          />
        )}

        <SettingRow
          title="Workspace topology"
          description={
            !hasBranches ? (
              'One workspace — this project has no repository.'
            ) : trunkOnly ? (
              <>
                This project keeps <strong>no worktrees</strong>: every task takes the trunk lease
                and runs serially in the checkout itself — best for small projects with occasional
                changes. New tasks follow Default workspace above. Switching back restores a
                worktree pool for parallel execution.
              </>
            ) : (
              <>
                Tasks run in parallel in pooled worktrees, one task per tree, while the trunk stays
                free for trunk work. Trunk-only removes the worktree directories and runs everything
                serially — best for small projects with occasional changes.
              </>
            )
          }
          control={
            <SettingButtonSelect
              value={trunkOnly ? 'trunk-only' : 'pooled'}
              options={[
                { value: 'pooled', label: 'Trunk + worktrees' },
                { value: 'trunk-only', label: 'Trunk only' }
              ]}
              disabled={busy || !hasBranches}
              ariaLabel="Workspace topology"
              title="Trunk + worktrees runs tasks in parallel in isolated checkouts; trunk-only keeps no worktrees and runs every task serially in the project checkout."
              onChange={(val) => void switchTopology(val === 'trunk-only')}
            />
          }
        />
        {!trunkOnly && (
          <>
            <SettingRow
              title="Workspace pool"
              description={
                hasBranches ? (
                  <>
                    <div>
                      {`${project.config.workspaces?.poolSize ?? 3} parallel worktree${(project.config.workspaces?.poolSize ?? 3) === 1 ? '' : 's'}. A full pool holds new tasks.`}
                    </div>
                    {poolMembers.length > 0 && (
                      <div className="tbl-path mono">
                        {poolMembers.map((m) => (
                          <div key={m.path}>{formatPoolMemberSize(m, nowMs)}</div>
                        ))}
                      </div>
                    )}
                    {extraPoolMembers.length > 0 && (
                      <div className="tbl-path mono">
                        <div>Retired slots above pool size:</div>
                        {extraPoolMembers.map((m) => (
                          <div key={m.path}>{formatPoolMemberSize(m, nowMs)}</div>
                        ))}
                        <div>
                          <button
                            type="button"
                            className="btn btn--quiet"
                            disabled={busy}
                            onClick={() => void pruneExtraWorkslots(extraPoolMembers.length)}
                          >
                            Remove extra workslots
                          </button>
                        </div>
                      </div>
                    )}
                  </>
                ) : (
                  'One workspace — this project has no repository.'
                )
              }
              control={
                <input
                  className="num-input"
                  type="number"
                  min={1}
                  max={32}
                  disabled={busy || !hasBranches}
                  aria-label="Workspace pool size"
                  defaultValue={project.config.workspaces?.poolSize ?? 3}
                  key={project.config.workspaces?.poolSize ?? 3}
                  onBlur={(e) => {
                    const next = Number(e.target.value)
                    void updatePoolSize(next)
                  }}
                />
              }
            />
            {hasBranches && (
              <>
                <TextPolicyRow
                  title="Prune on release"
                  value={(project.config.workspaces?.pruneOnRelease ?? []).join(', ')}
                  placeholder="release, out"
                  disabled={busy}
                  ariaLabel="Prune on release directories"
                  onSave={(val) => apply({ pruneOnRelease: parseCsv(val) })}
                  description="Ignored build output to delete when a workspace is released. Tracked files are never deleted."
                />

                <SettingRow
                  title="Shared dependency store"
                  description={
                    <>
                      <div>
                        {poolStorage
                          ? formatDependencyStoreStatus(poolStorage.dependencyStore, nowMs)
                          : 'Measuring dependency store…'}
                      </div>
                      {poolStorage?.dependencyStore.storeDir && (
                        <div className="tbl-path mono" title={poolStorage.dependencyStore.storeDir}>
                          {poolStorage.dependencyStore.storeDir}
                        </div>
                      )}
                      {depHookMissingCmd && (
                        <div className="note">
                          Enter an install command below and click Save to enable Hook mode.
                        </div>
                      )}
                    </>
                  }
                  control={
                    <SettingButtonSelect
                      className="finish-picker setting-row-control-select"
                      value={depModeDraft}
                      options={[
                        { value: 'off', label: 'Off' },
                        { value: 'pnpm', label: 'pnpm' },
                        { value: 'npm-cache', label: 'npm cache' },
                        { value: 'hook', label: 'Hook' }
                      ]}
                      disabled={busy}
                      ariaLabel="Shared dependency store"
                      title="Share a package store or cache across pooled slots to cut workspace disk usage and install time."
                      onChange={(val) => {
                        const mode = val as DependencyStoreMode | 'off'
                        setDepModeDraft(mode)
                        if (mode === 'off') {
                          if (storedDep) apply({ dependencyStore: null })
                          return
                        }
                        if (mode === 'hook' && !depCmdDraft.trim()) {
                          return
                        }
                        saveDependencyStore(mode, depCmdDraft, depLockDraft)
                      }}
                    />
                  }
                />

                {depModeDraft !== 'off' && (
                  <>
                    <SettingRow
                      title="Dependency install command"
                      description={
                        depModeDraft === 'hook'
                          ? 'Required in Hook mode. Executed when preparing a pooled slot whose lockfiles changed.'
                          : 'Optional override run inside prepared slots using the shared package store.'
                      }
                      control={
                        <div className="project-setting-text-control">
                          <input
                            className="text-input"
                            value={depCmdDraft}
                            placeholder={
                              depModeDraft === 'pnpm'
                                ? 'pnpm install --frozen-lockfile --prefer-offline'
                                : depModeDraft === 'npm-cache'
                                  ? 'npm ci --prefer-offline'
                                  : 'node scripts/setup-deps.mjs'
                            }
                            disabled={busy}
                            aria-label="Dependency store install command"
                            onChange={(e) => setDepCmdDraft(e.target.value)}
                          />
                          <button
                            type="button"
                            className="btn btn--primary"
                            disabled={busy || !depCmdDirty}
                            onClick={() => saveDependencyStore(depModeDraft, depCmdDraft, depLockDraft)}
                          >
                            Save
                          </button>
                        </div>
                      }
                    />
                    <SettingRow
                      title="Dependency lockfiles"
                      description="Comma-separated repo-relative lockfiles watched before reusing cached dependencies."
                      control={
                        <div className="project-setting-text-control">
                          <input
                            className="text-input"
                            value={depLockDraft}
                            placeholder="pnpm-lock.yaml, package-lock.json"
                            disabled={busy}
                            aria-label="Dependency store lockfiles"
                            onChange={(e) => setDepLockDraft(e.target.value)}
                          />
                          <button
                            type="button"
                            className="btn btn--primary"
                            disabled={busy || !depLockDirty}
                            onClick={() => saveDependencyStore(depModeDraft, depCmdDraft, depLockDraft)}
                          >
                            Save
                          </button>
                        </div>
                      }
                    />
                  </>
                )}

                <SettingRow
                  title="Copy-on-write slot cloning"
                  description={
                    <>
                      <div>
                        {poolStorage
                          ? formatCowCapability(poolStorage.cow, nowMs)
                          : 'Probing volume copy-on-write support…'}
                      </div>
                      {cowEnabled && poolStorage && !poolStorage.cow.supported && (
                        <div className="warn">
                          Copy-on-write is enabled, but {poolStorage.cow.reason}.
                        </div>
                      )}
                    </>
                  }
                  control={
                    <div className="tbl-actions">
                      <button
                        type="button"
                        className="btn btn--ghost"
                        disabled={busy || probingStorage}
                        title="Re-probe volume copy-on-write support."
                        onClick={() => void reloadStorage(true)}
                      >
                        {probingStorage ? 'Probing…' : 'Re-probe'}
                      </button>
                      <SettingSwitch
                        label="Copy-on-write slot cloning"
                        on={cowEnabled}
                        busy={busy}
                        title="Seed pooled slots with copy-on-write clones when supported by this volume."
                        onToggle={() =>
                          apply({
                            cow: {
                              enabled: !cowEnabled,
                              ...(cowSeedPaths.length > 0 ? { seedPaths: cowSeedPaths } : {})
                            }
                          })
                        }
                      />
                    </div>
                  }
                />

                {cowEnabled && (
                  <TextPolicyRow
                    title="CoW seed paths"
                    value={cowSeedPaths.join(', ')}
                    placeholder="node_modules"
                    disabled={busy}
                    ariaLabel="Copy-on-write seed paths"
                    onSave={(val) => {
                      const seedPaths = parseCsv(val)
                      apply({
                        cow: {
                          enabled: true,
                          ...(seedPaths.length > 0 ? { seedPaths } : {})
                        }
                      })
                    }}
                    description="Comma-separated repo-relative paths to copy-on-write clone into prepared slots."
                  />
                )}

                <SettingRow
                  title="LoomFS workspace backend"
                  description={
                    <>
                      <div>
                        {poolStorage
                          ? formatLoomFsStatus(poolStorage.loomfs)
                          : 'Checking LoomFS status…'}
                      </div>
                      {poolStorage?.loomfs?.workspaceId && (
                        <div className="tbl-path mono" title={poolStorage.loomfs.workspaceId}>
                          {`workspace: ${poolStorage.loomfs.workspaceId}`}
                        </div>
                      )}
                      {loomfsEnabled &&
                        poolStorage?.loomfs &&
                        (!poolStorage.loomfs.daemonReachable || !poolStorage.loomfs.mounted) && (
                          <div className="warn">{poolStorage.loomfs.reason}</div>
                        )}
                    </>
                  }
                  control={
                    <SettingSwitch
                      label="LoomFS workspace backend"
                      on={loomfsEnabled}
                      busy={busy}
                      title="Use an opt-in LoomFS daemon to deduplicate workspace storage across slots."
                      onToggle={() => saveLoomFs({ enabled: !loomfsEnabled })}
                    />
                  }
                />

                {loomfsEnabled && (
                  <>
                    <SettingRow
                      title="LoomFS mode"
                      description={
                        project.vcs === 'git'
                          ? 'Mode A shares one pool root mount; Mode B mounts each slot with zero-checkout Git snapshots.'
                          : 'Mode B (per-slot zero-checkout) requires a git project.'
                      }
                      control={
                        <SettingButtonSelect
                          className="finish-picker setting-row-control-select"
                          value={loomfsMode}
                          options={
                            project.vcs === 'git'
                              ? [
                                  { value: 'pool', label: 'Mode A (pool root)' },
                                  { value: 'slot', label: 'Mode B (per-slot zero-checkout)' }
                                ]
                              : [{ value: 'pool', label: 'Mode A (pool root)' }]
                          }
                          disabled={busy}
                          ariaLabel="LoomFS mode"
                          onChange={(val) => saveLoomFs({ mode: val as LoomFsMode })}
                        />
                      }
                    />
                    <SettingRow
                      title="LoomFS Git fsmonitor"
                      description="Enable LoomFS-backed core.fsmonitor on Mode B slot checkouts."
                      control={
                        <SettingSwitch
                          label="LoomFS Git fsmonitor"
                          on={loomfsFsmonitor}
                          busy={busy}
                          title="Configure core.fsmonitor inside Mode B slot workspaces."
                          onToggle={() => saveLoomFs({ fsmonitor: !loomfsFsmonitor })}
                        />
                      }
                    />
                    <TextPolicyRow
                      title="LoomFS passthrough dirs"
                      value={loomfsPassthroughDirs.join(', ')}
                      placeholder="target, node_modules"
                      disabled={busy}
                      ariaLabel="LoomFS passthrough directories"
                      onSave={(val) => saveLoomFs({ passthroughDirs: parseCsv(val) })}
                      description="Comma-separated repo-relative directories passed through directly to NTFS (excluded from snapshots)."
                    />
                    <TextPolicyRow
                      title="LoomFS read-only globs"
                      value={loomfsReadonlyGlobs.join(', ')}
                      placeholder="assets/**"
                      disabled={busy}
                      ariaLabel="LoomFS read-only globs"
                      onSave={(val) => saveLoomFs({ readonlyGlobs: parseCsv(val) })}
                      description="Comma-separated globs mounted read-only inside LoomFS workspaces."
                    />
                    <SettingRow
                      title="LoomFS trunk mount"
                      description={
                        <>
                          <div>
                            {poolStorage
                              ? formatLoomFsTrunkStatus(poolStorage.loomfs?.trunk)
                              : 'Checking trunk mount status…'}
                          </div>
                          {poolStorage?.loomfs?.trunk?.mountPath && (
                            <div
                              className="tbl-path mono"
                              title={poolStorage.loomfs.trunk.mountPath}
                            >
                              {poolStorage.loomfs.trunk.mountPath}
                            </div>
                          )}
                          {loomfsTrunkEnabled &&
                            poolStorage?.loomfs?.trunk &&
                            !poolStorage.loomfs.trunk.mounted && (
                              <div className="warn">{poolStorage.loomfs.trunk.reason}</div>
                            )}
                          <div className="note">
                            Fail-closed: never overwrites or moves an existing unmounted NTFS trunk directory.
                          </div>
                        </>
                      }
                      control={
                        <SettingSwitch
                          label="LoomFS trunk mount"
                          on={loomfsTrunkEnabled}
                          busy={busy}
                          title="Mount project.root on a persistent LoomFS workspace shared with Mode B slots."
                          onToggle={() =>
                            saveLoomFs({}, { enabled: !loomfsTrunkEnabled })
                          }
                        />
                      }
                    />
                    {loomfsTrunkEnabled && (
                      <>
                        <TextPolicyRow
                          title="Trunk workspace name"
                          value={loomfsTrunkWorkspaceName}
                          placeholder={`auto (trunk-${project.id})`}
                          disabled={busy}
                          ariaLabel="LoomFS trunk workspace name"
                          onSave={(val) =>
                            saveLoomFs({}, { enabled: true, workspaceName: val.trim() })
                          }
                          description="Optional persistent LoomFS workspace name for the trunk mount."
                        />
                        <TextPolicyRow
                          title="Trunk passthrough dirs"
                          value={loomfsTrunkPassthroughDirs.join(', ')}
                          placeholder=".git, .jj, internal_assets"
                          disabled={busy}
                          ariaLabel="LoomFS trunk passthrough directories"
                          onSave={(val) =>
                            saveLoomFs({}, { enabled: true, passthroughDirs: parseCsv(val) })
                          }
                          description="Comma-separated trunk-relative directories kept on NTFS (.git and .jj are always preserved)."
                        />
                        <TextPolicyRow
                          title="Trunk snapshot excludes"
                          value={loomfsTrunkSnapshotExcludes.join(', ')}
                          placeholder="backend/data, internal_assets, internal_docs"
                          disabled={busy}
                          ariaLabel="LoomFS trunk snapshot excludes"
                          onSave={(val) =>
                            saveLoomFs({}, { enabled: true, snapshotExcludes: parseCsv(val) })
                          }
                          description="Comma-separated repo-relative paths excluded from Mode B base snapshots."
                        />
                        <TextPolicyRow
                          title="Trunk read-only globs"
                          value={loomfsTrunkReadonlyGlobs.join(', ')}
                          placeholder="frontend/assets/**"
                          disabled={busy}
                          ariaLabel="LoomFS trunk read-only globs"
                          onSave={(val) =>
                            saveLoomFs({}, { enabled: true, readonlyGlobs: parseCsv(val) })
                          }
                          description="Comma-separated globs mounted read-only on the trunk mount."
                        />
                      </>
                    )}
                  </>
                )}
              </>
            )}
          </>
        )}
        {note && <p className="note">{note}</p>}
      </div>
    </div>
  )
}

/**
 * A setting whose value is typed rather than chosen.
 *
 * ⚠️ Saved on a button, never on every keystroke: each save rewrites a **committed file**, and a
 * branch name half-typed is a branch name that does not exist.
 */
function TextPolicyRow({
  title,
  value,
  placeholder,
  description,
  disabled,
  ariaLabel,
  multiline,
  onSave
}: {
  title: string
  value: string
  placeholder: string
  description: string
  disabled: boolean
  ariaLabel: string
  multiline?: boolean
  onSave: (value: string) => void
}): React.JSX.Element {
  const [text, setText] = useState(value)
  useEffect(() => setText(value), [value])
  const dirty = text.trim() !== value.trim()

  return (
    <SettingRow
      title={title}
      description={description}
      control={
        <div className="project-setting-text-control">
          {multiline ? (
            <textarea
              className="text-input project-setting-textarea"
              rows={4}
              value={text}
              placeholder={placeholder}
              disabled={disabled}
              aria-label={ariaLabel}
              onChange={(e) => setText(e.target.value)}
            />
          ) : (
            <input
              className="text-input"
              value={text}
              placeholder={placeholder}
              disabled={disabled}
              aria-label={ariaLabel}
              onChange={(e) => setText(e.target.value)}
            />
          )}
          <button
            className="btn btn--primary"
            disabled={disabled || !dirty}
            onClick={() => onSave(text)}
          >
            Save
          </button>
        </div>
      }
    />
  )
}

/**
 * What an agent starting **cold** in this project is told before it is told the task.
 *
 * ⛔ **Cold only, and the panel says so, because that is the part nobody would guess.** Both settings
 * here travel on exactly the prompts that restate the task's own instruction — a session already
 * holding this task's context has read them, and orientation is worth one telling. An operator who
 * thought this was every-turn text would write it far shorter than it deserves to be.
 *
 * ⛔ **Nothing is named that is not on disk**, so this panel reads the disk rather than assuming.
 * `project.inspect` is the same read-only probe the add wizard runs on every keystroke, and it is
 * what lets the row say *which* docs were found instead of listing three names the repository may
 * not have.
 */
function ColdStartPanel({
  project,
  setPolicy
}: {
  project: ProjectRecord
  setPolicy: (patch: ProjectPolicyPatch) => Promise<void>
}): React.JSX.Element {
  // ⚠️ The orientation docs, then the contributing guide wherever it lives — the prompt's order.
  const [docs, setDocs] = useState<string[] | null>(null)
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    setDocs(null)
    void rpc('project.inspect', { root: project.root })
      .then((r) => setDocs([...ORIENTATION_READING_ORDER.filter((name) => r.docs[name]), ...(r.contributing ? [r.contributing] : [])]))
      .catch(() => setDocs([]))
  }, [project.root])

  const apply = (patch: ProjectPolicyPatch): void => {
    setBusy(true)
    void setPolicy(patch)
      .catch(() => undefined)
      .finally(() => setBusy(false))
  }

  const choice = projectOrientationChoice(project)
  const found = docs ?? []
  // ⚠️ Three states, not two. "None of them are here" and "we have not looked yet" are different
  // answers, and showing the first while the probe is still out would tell an operator their repo
  // has no docs a moment before the row changes its mind.
  const description =
    docs === null
      ? 'Looking at the project directory…'
      : choice === 'off'
        ? 'A cold prompt says nothing about this project’s docs.'
        : found.length > 0
          ? `A cold prompt tells the agent to read ${found.join(', ')} first.`
          : 'None of AGENTS.md, HANDOFF.md, README.md or a CONTRIBUTING.md are in the project, so nothing is named.'

  return (
    <div className="panel">
      <header className="panel-head">
        <div>
          <h2>Cold start</h2>
          <p className="panel-sub">
            What an agent is told before the task itself, and <em>only</em> when it is starting
            without this task&rsquo;s context. A session that already holds the task has read this,
            so it is never repeated.
          </p>
        </div>
      </header>

      <div className="setting-list">
        <SettingRow
          title="Orientation docs"
          description={description}
          control={
            <SettingButtonSelect
              className="finish-picker setting-row-control-select"
              value={choice}
              options={[
                { value: 'auto', label: ORIENTATION_LABELS.auto },
                { value: 'off', label: ORIENTATION_LABELS.off }
              ]}
              disabled={busy}
              ariaLabel="Project orientation docs"
              title="Name this project's orientation docs at the top of a cold prompt. Only the ones actually on disk are named."
              onChange={(val) => apply({ promptOrientation: val as OrientationChoice })}
            />
          }
        />

        <TextPolicyRow
          title="Seeding prompt"
          value={project.config.prompt?.seed ?? ''}
          placeholder="Read CLAUDE.md before you start. The API contract lives in docs/api.md."
          multiline
          disabled={busy}
          ariaLabel="Project seeding prompt"
          onSave={(val) => apply({ promptSeed: val })}
          description={
            project.config.prompt?.seed
              ? 'Sent verbatim after the doc line, on every cold prompt in this project.'
              : 'Your own opening instruction, sent after the doc line. Empty sends nothing.'
          }
        />
      </div>
    </div>
  )
}

function EpochRolloutPanel({
  project,
  settings,
  setPolicy
}: {
  project: ProjectRecord
  settings: Settings | null
  setPolicy: (patch: ProjectPolicyPatch) => Promise<void>
}): React.JSX.Element {
  const [busy, setBusy] = useState(false)
  const epoch = project.config.session?.epoch ?? {}
  const fleetMode = settings?.epochRolloutMode ?? 'conversations'
  const fleetThresholdK = Math.round((settings?.epochThresholdTokens ?? 500_000) / 1000)
  const fleetPct = Math.round((settings?.epochThresholdPct ?? 0.65) * 100)
  const [thresholdK, setThresholdK] = useState(
    epoch.thresholdTokens ? String(Math.round(epoch.thresholdTokens / 1000)) : ''
  )
  const [thresholdPct, setThresholdPct] = useState(
    epoch.thresholdPct ? String(Math.round(epoch.thresholdPct * 100)) : ''
  )
  useEffect(() => {
    setThresholdK(epoch.thresholdTokens ? String(Math.round(epoch.thresholdTokens / 1000)) : '')
    setThresholdPct(epoch.thresholdPct ? String(Math.round(epoch.thresholdPct * 100)) : '')
  }, [epoch.thresholdTokens, epoch.thresholdPct])

  const applyEpoch = (patch: Partial<ProjectEpochPolicy>): void => {
    setBusy(true)
    const merged: ProjectEpochPolicy = { ...epoch, ...patch }
    void setPolicy({ epoch: merged })
      .catch(() => undefined)
      .finally(() => setBusy(false))
  }

  return (
    <div className="panel">
      <header className="panel-head">
        <div>
          <h2>Context rollout (Epochs)</h2>
          <p className="panel-sub">
            Start a fresh conversation inside the same task with a curated Epoch Brief instead of
            relying on compaction. Written under <span className="mono">session.epoch</span> in{' '}
            <span className="mono">project.json</span>.
          </p>
        </div>
      </header>

      <div className="setting-list">
        <SettingRow
          title="Rollout mode"
          description={`Controls whether tasks in this project roll out into fresh epochs. Fleet default: ${FLEET_EPOCH_MODE_LABELS[fleetMode]}.`}
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Project epoch rollout mode"
              value={epoch.mode ?? 'inherit'}
              disabled={busy}
              onChange={(e) => applyEpoch({ mode: e.target.value as ProjectEpochMode })}
            >
              <option value="inherit">inherit ({FLEET_EPOCH_MODE_LABELS[fleetMode]})</option>
              <option value="conversations">conversations only</option>
              <option value="epoch">always roll out into epochs</option>
              <option value="compact">compact instead of epochs</option>
              <option value="off">off</option>
            </select>
          }
        />

        <SettingRow
          title="Threshold override"
          description={`Leave blank to inherit fleet defaults (${fleetThresholdK}k tokens, max ${fleetPct}% of model window).`}
          control={
            <div className="epoch-settings-inline">
              <label className="epoch-settings-field">
                <span>Tokens (k)</span>
                <input
                  type="number"
                  className="text-input epoch-num-input"
                  min={50}
                  max={2000}
                  step={50}
                  placeholder={String(fleetThresholdK)}
                  disabled={busy}
                  value={thresholdK}
                  onChange={(e) => setThresholdK(e.target.value)}
                />
              </label>
              <label className="epoch-settings-field">
                <span>Max %</span>
                <input
                  type="number"
                  className="text-input epoch-num-input"
                  min={25}
                  max={95}
                  step={5}
                  placeholder={String(fleetPct)}
                  disabled={busy}
                  value={thresholdPct}
                  onChange={(e) => setThresholdPct(e.target.value)}
                />
              </label>
              <button
                type="button"
                className="btn btn--primary"
                disabled={busy}
                onClick={() => {
                  const k = thresholdK.trim() ? Number(thresholdK) : null
                  const pct = thresholdPct.trim() ? Number(thresholdPct) : null
                  applyEpoch({
                    thresholdTokens:
                      k !== null && Number.isFinite(k) && k >= 50
                        ? Math.min(2000, Math.round(k)) * 1000
                        : null,
                    thresholdPct:
                      pct !== null && Number.isFinite(pct) && pct >= 25
                        ? Math.min(95, Math.round(pct)) / 100
                        : null
                  })
                }}
              >
                Save
              </button>
            </div>
          }
        />

        <SettingRow
          title="Brief generation"
          description={
            epoch.briefMode
              ? EPOCH_BRIEF_MODE_LABELS[epoch.briefMode]
              : 'Inherits fleet default.'
          }
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Project epoch brief mode"
              value={epoch.briefMode ?? 'inherit'}
              disabled={busy}
              onChange={(e) =>
                applyEpoch({
                  briefMode:
                    e.target.value === 'inherit' ? null : (e.target.value as EpochBriefMode)
                })
              }
            >
              <option value="inherit">inherit</option>
              <option value="hybrid">{EPOCH_BRIEF_MODE_LABELS.hybrid}</option>
              <option value="daemon">{EPOCH_BRIEF_MODE_LABELS.daemon}</option>
            </select>
          }
        />

        <SettingRow
          title="Roll out after vendor auto-compact"
          description="When a CLI performs its own auto-compaction/checkpoint, start a fresh epoch at the next turn boundary."
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Project roll out after vendor auto-compact"
              value={
                epoch.rolloutOnVendorCompact === undefined ||
                epoch.rolloutOnVendorCompact === null
                  ? 'inherit'
                  : epoch.rolloutOnVendorCompact
                    ? 'on'
                    : 'off'
              }
              disabled={busy}
              onChange={(e) =>
                applyEpoch({
                  rolloutOnVendorCompact:
                    e.target.value === 'inherit' ? null : e.target.value === 'on'
                })
              }
            >
              <option value="inherit">inherit</option>
              <option value="on">on</option>
              <option value="off">off</option>
            </select>
          }
        />

        <TextPolicyRow
          title="Rollout instructions"
          value={epoch.instructions ?? ''}
          placeholder="Read AGENTS.md and HANDOFF.md first. Keep tests green before committing."
          multiline
          disabled={busy}
          ariaLabel="Project epoch rollout instructions"
          onSave={(val) => applyEpoch({ instructions: val.trim() ? val.trim() : null })}
          description="Optional fresh-start guidance included in every Epoch Brief in this project. Empty inherits fleet instructions."
        />
      </div>
    </div>
  )
}

/**
 * The commands that decide whether work is verified.
 *
 * ⛔ **This list is what the verifying finish policies are trusting.** `commit-and-verify` and
 * `commit-and-merge` say the work was checked; what they actually did was run these, in this order,
 * stopping at the first failure. An empty list means they verified nothing — which is every project
 * on its first day — so the emptiness is stated here rather than left to be discovered when a policy
 * called something verified.
 *
 * ⚠️ One command per line, because that is what it is: an ordered list of shell commands, and the
 * cheap ones belong first so a red one stops the run before the slow ones start.
 */
function ChecksPanel({
  project,
  fleetFinish
}: {
  project: ProjectRecord
  fleetFinish: Settings['finishPolicy']
}): React.JSX.Element {
  // ⚠️ Joined once and depended on as a string. The array identity changes on every refresh of an
  // unchanged project, so depending on the array would reset the box under somebody mid-edit.
  const declaredText = (project.config?.check ?? []).join('\n')
  const declared = declaredText ? declaredText.split('\n') : []
  const [text, setText] = useState(declaredText)
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string | null>(null)
  const [suggested, setSuggested] = useState<string[]>([])

  useEffect(() => setText(declaredText), [declaredText])
  useEffect(() => {
    void rpc('project.proposeChecks', { id: project.id })
      .then((r) => setSuggested(r.checks))
      .catch(() => setSuggested([]))
  }, [project.id])

  const lines = text.split('\n').map((l) => l.trim()).filter(Boolean)
  const dirty = lines.join('\n') !== declared.join('\n')
  // ⛔ Asked of the policy this project actually resolves to, not of the fleet's. A project that has
  // overridden its finish policy to `commit-only` is not verifying anything and is not lying about
  // it, and warning it about an empty list would be noise.
  const warning = verificationWarning(resolveFinishPolicy(null, project, fleetFinish).policy, declared.length)

  const save = async (): Promise<void> => {
    setBusy(true)
    setNote(null)
    try {
      await rpc('project.setChecks', { id: project.id, checks: lines })
      setNote(`Saved ${lines.length} command(s) to project.json.`)
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  // ⛔ A task, not an edit. An agent working out what a project's checks should be is ordinary work
  // with a reviewable diff; an agent quietly rewriting the gate that decides whether its own work is
  // verified is not. The button files the first and can never do the second.
  const fileTask = async (): Promise<void> => {
    setBusy(true)
    setNote(null)
    try {
      const task = await rpc('task.create', {
        title: `Work out the check commands for ${project.name}`,
        projectId: project.id,
        prompt:
          'Work out which commands should verify this project before work is landed, and write them ' +
          'into `.warmstart/project.json` under `check`, as an ordered array of shell ' +
          'commands. Cheap and fast ones first, so a failure stops the run early. They must exit ' +
          'non-zero on failure and must not need a network or an interactive terminal. ' +
          `Currently declared: ${declared.length > 0 ? declared.join(', ') : 'nothing'}. ` +
          'Do not weaken or remove an existing check without saying why in the commit message.'
      })
      setNote(`Filed as t${task.seq}.`)
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="panel checks-panel">
      <header className="panel-head">
        <div>
          <h2>Verification</h2>
          <p className="panel-sub">
            Run in the task&rsquo;s workspace after the agent commits, in this order, stopping at the
            first failure. A failure rests the task with the output; nothing is merged.
          </p>
        </div>
      </header>
      {warning && <p className="warn">{warning}</p>}
      <textarea
        className="text-input checks-input"
        rows={Math.max(4, lines.length + 1)}
        value={text}
        disabled={busy}
        spellCheck={false}
        placeholder="npm run typecheck&#10;npm run lint&#10;npm test"
        onChange={(e) => setText(e.target.value)}
      />
      <div className="checks-actions">
        <button className="btn btn--primary" disabled={busy || !dirty} onClick={() => void save()}>
          {busy ? 'Saving…' : 'Save to project.json'}
        </button>
        {suggested.length > 0 && (
          <button
            className="btn btn--ghost"
            disabled={busy || suggested.join('\n') === lines.join('\n')}
            title={`Suggested from this project’s package.json: ${suggested.join(', ')}`}
            onClick={() => setText(suggested.join('\n'))}
          >
            Use suggested ({suggested.length})
          </button>
        )}
        <button
          className="btn btn--ghost"
          disabled={busy}
          title="Files an ordinary task. The agent proposes the list as a commit you review — it never edits this in place."
          onClick={() => void fileTask()}
        >
          File a task to work them out
        </button>
      </div>
      {note && <p className="note">{note}</p>}
    </div>
  )
}

/**
 * The commands that run after work reaches the trunk.
 *
 * ⛔ **After the merge, never before it — and a red step here lands nothing and un-lands
 * nothing.** The checks above gate whether the work may merge; these run once it has, in the
 * trunk checkout, in order, stopping at the first failure. A failure is reported on the
 * thread with the output; the task stays landed. An empty list runs nothing, which is every
 * project on its first day.
 *
 * ⚠️ One command per line, like the checks. These are the operator's own commands running with
 * the daemon's authority — a deploy script, a notification, a mirror push — so they belong to
 * the project, in its committed `project.json`, exactly like the check list.
 */
function PostLandingPanel({ project }: { project: ProjectRecord }): React.JSX.Element {
  // ⚠️ Joined once and depended on as a string, for the same reason as the checks box above:
  // the array identity changes on every refresh of an unchanged project.
  const declaredText = (project.config?.postLanding ?? []).join('\n')
  const declared = declaredText ? declaredText.split('\n') : []
  const [text, setText] = useState(declaredText)
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string | null>(null)

  useEffect(() => setText(declaredText), [declaredText])

  const lines = text.split('\n').map((l) => l.trim()).filter(Boolean)
  const dirty = lines.join('\n') !== declared.join('\n')

  const save = async (): Promise<void> => {
    setBusy(true)
    setNote(null)
    try {
      await rpc('project.setPostLanding', { id: project.id, commands: lines })
      setNote(`Saved ${lines.length} command(s) to project.json.`)
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="panel checks-panel">
      <header className="panel-head">
        <div>
          <h2>Post-landing</h2>
          <p className="panel-sub">
            Run in the trunk checkout after a merge lands, in this order, stopping at the
            first failure. A failure is reported on the thread; the landing stands.
          </p>
        </div>
      </header>
      <textarea
        className="text-input checks-input"
        rows={Math.max(2, lines.length + 1)}
        value={text}
        disabled={busy}
        spellCheck={false}
        placeholder="./scripts/deploy_dist.sh --go"
        onChange={(e) => setText(e.target.value)}
      />
      <div className="checks-actions">
        <button className="btn btn--primary" disabled={busy || !dirty} onClick={() => void save()}>
          {busy ? 'Saving…' : 'Save to project.json'}
        </button>
      </div>
      {note && <p className="note">{note}</p>}
    </div>
  )
}

/**
 * What this project contends for.
 *
 * ⛔ **This project's, not the fleet's.** The page used to end with every resource in the install —
 * a browser profile belonging to another project, another project's landing lock — under a heading
 * that explained the concept and not the rows. The fleet-wide table still exists, on Settings ›
 * Global, where a fleet-wide list belongs.
 *
 * ⚠️ Shown because it is the answer to *why has nothing started yet*: a task whose project has no
 * free workspace is **held**, not failed, and a held task looks identical to an idle one until you
 * can see that the pool is full.
 */
function ProjectResources({
  project,
  resources
}: {
  project: ProjectRecord
  resources: ResourceAvailability[]
}): React.JSX.Element | null {
  const mine = resources.filter((r) => r.resource.projectId === project.id)
  if (mine.length === 0) return null

  return (
    <div className="panel">
      <header className="panel-head">
        <div>
          <h2>What this project contends for</h2>
          <p className="panel-sub">
            The scheduler hands these out rather than letting runs lock against each other. A task
            that cannot get one waits — it is never failed for want of a workspace.
          </p>
        </div>
      </header>
      <table className="tbl">
        <thead>
          <tr>
            <th>Resource</th>
            <th>Kind</th>
            <th>Free</th>
            <th>Held by</th>
          </tr>
        </thead>
        <tbody>
          {mine.map((r) => (
            <tr key={r.resource.id}>
              <td>
                <span className="tbl-strong">{r.resource.label}</span>
                <div className="tbl-path mono">{r.resource.id}</div>
              </td>
              <td className="dim">{r.resource.kind}</td>
              <td className="num">
                {r.free}/{r.resource.capacity}
              </td>
              <td className="dim">
                {r.inUse === 0
                  ? 'nothing'
                  : (r.claims ?? [])
                      .filter((c) => c.releasedAt === null)
                      .map((c) => c.holder)
                      .join(', ') || `${r.inUse} in use`}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}
