import { WorkerModelPicker, workerModelLabel, type WorkerModelChoice } from '../../../renderer/src/components/WorkerModelPicker'
import { useEffect, useState } from 'react'
import type { ModelOptions, RpcResult } from '@shared/protocol'
import type { Project } from '@shared/tasks'
import { RemoteError, rpc } from '../api.js'
import { routingModels, routingWorkers } from '../lib/routing.js'

/** File a task: project, prompt, optional model, priority. Then open what was filed. */
export function NewScreen({ openTask }: { openTask: (id: string) => void }): React.JSX.Element {
  const [projects, setProjects] = useState<Project[]>([])
  const [fleet, setFleet] = useState<RpcResult<'fleet.list'>>([])
  const [models, setModels] = useState<ModelOptions[]>([])
  const [projectId, setProjectId] = useState('')
  const [prompt, setPrompt] = useState('')
  const [smartRouteEnabled, setSmartRouteEnabled] = useState(false)
  const [route, setRoute] = useState<WorkerModelChoice>({ workerId: '', model: '__auto__' })
  const [priority, setPriority] = useState<'P0' | 'P1' | 'P2' | 'P3'>('P2')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    void Promise.all([
      rpc('project.list', undefined),
      rpc('model.options', undefined),
      rpc('fleet.list', undefined),
      rpc('cost.report', undefined).catch(() => null)
    ])
      .then(([p, m, f, cost]) => {
        setProjects(p)
        setModels(m)
        setFleet(f)
        if (cost?.settings?.smartRouteEnabled) {
          setSmartRouteEnabled(true)
          setRoute((prev) =>
            !prev.workerId && prev.model === '__auto__' ? { workerId: '', model: '__smart__' } : prev
          )
        }
        if (p[0]) setProjectId(p[0].id)
        setError(null)
      })
      .catch((err: unknown) => {
        if (!(err instanceof RemoteError && err.status === 401)) {
          setError(err instanceof Error ? err.message : 'Could not load.')
        }
      })
  }, [])

  const submit = async (): Promise<void> => {
    if (prompt.trim().length === 0 || projectId.length === 0 || busy) return
    setBusy(true)
    setError(null)
    try {
      const created = await rpc('task.create', {
        title: prompt.trim(),
        projectId,
        priority,
        constraints: {
          ...(route.workerId ? { workerId: route.workerId } : {}),
          ...(route.model === '__smart__'
            ? { modelPolicy: 'smart' as const }
            : route.model === '__auto__'
              ? {}
              : route.model
                ? { model: route.model }
                : { modelPolicy: 'inherit' as const }),
          ...(route.effort ? { effort: route.effort } : {})
        }
      })
      openTask(created.id)
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Filing failed. Try again.')
    } finally {
      setBusy(false)
    }
  }

  const workers = routingWorkers(fleet)
  const modelsFor = (id: string) => routingModels(fleet, models, id, smartRouteEnabled)
  const routeModel = modelsFor(route.workerId).find((model) => model.value === route.model)?.label

  return (
    <div className="m-screen">
      <label className="m-field">
        <span>Project</span>
        <select className="m-input" value={projectId} onChange={(e) => setProjectId(e.target.value)}>
          {projects.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
      </label>
      <label className="m-field">
        <span>What needs doing</span>
        <textarea
          className="m-input m-textarea"
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
          placeholder="One task, plain words…"
          rows={4}
        />
      </label>
      <div className="m-field">
        <span>Assignment</span>
        <WorkerModelPicker choice={route} label={workerModelLabel(workers, route, routeModel)}
          workers={workers} optionsFor={modelsFor} onChange={setRoute} disabled={busy} />
      </div>
      <label className="m-field">
        <span>Priority</span>
        <select className="m-input" value={priority} onChange={(e) => setPriority(e.target.value as typeof priority)}>
          {(['P0', 'P1', 'P2', 'P3'] as const).map((p) => (
            <option key={p} value={p}>
              {p}
            </option>
          ))}
        </select>
      </label>
      {error && <p className="m-error" role="alert">{error}</p>}
      <button
        className="m-btn m-btn--primary"
        disabled={busy || prompt.trim().length === 0 || projectId.length === 0}
        onClick={() => void submit()}
      >
        {busy ? 'Filing…' : 'File task'}
      </button>
    </div>
  )
}
