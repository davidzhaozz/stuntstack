import { useCallback, useState, useEffect } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, day, lastPart, message, open, usePoll } from './ui'

const sample = JSON.stringify({
  family: 'web', requiresCompatibilities: ['FARGATE'], networkMode: 'awsvpc', cpu: '256', memory: '512',
  containerDefinitions: [
    { name: 'app', image: 'nginx:alpine', portMappings: [{ containerPort: 80 }] },
    { name: 'sidecar', image: 'curlimages/curl', essential: false, command: ['sh', '-c', 'while true; do curl -sI http://localhost | head -1; sleep 5; done'], dependsOn: [{ containerName: 'app', condition: 'START' }] },
  ],
}, null, 2)
const shortId = (arn: string) => lastPart(arn).slice(0, 8)
const definition = (arn: string) => arn.split('/').pop()!
const tone = (bad: boolean, good: boolean) => (bad ? 'error' : good ? 'good' : 'hint')

export const Ecs = ({ name }: { name: string }) => (
  <Browse title="Clusters" path="ecs" chosen={name} list={api.listClusters} idOf={c => c.clusterName} label={c => c.clusterName} note={c => `${c.runningTasksCount} running${c.pendingTasksCount ? `, ${c.pendingTasksCount} starting` : ''}`}
    create="Create cluster" onCreate={(close, reload) => <Create onClose={close} onDone={n => { reload(); open('ecs', n) }} />} empty="No clusters yet. A cluster is a name that groups your services and tasks." choose="Choose a cluster to see its services and tasks.">
    {(c, reload) => <View c={c} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  return (
    <Dialog title="Create cluster" action="Create cluster" onClose={onClose} onSubmit={async () => { await api.createCluster(name); onDone(name) }}>
      <label>Name<input autoFocus required pattern="[A-Za-z0-9_\-]{1,255}" title="Letters, numbers, hyphens and underscores" value={name} onChange={e => setName(e.target.value)} placeholder="main" /></label>
    </Dialog>
  )
}

function Run({ cluster, onClose, onDone }: { cluster: string; onClose: () => void; onDone: (task: string) => void }) {
  const [all, setAll] = useState<string[]>([])
  const [chosen, setChosen] = useState('')
  const [text, setText] = useState(sample)
  useEffect(() => { api.listDefinitions().then(d => { setAll(d); setChosen(d[0] ?? '') }, () => {}) }, [])
  return (
    <Dialog title="Run a task" action="Run task" onClose={onClose} onSubmit={async () => onDone(await api.runTask(cluster, chosen || await api.registerDefinition(text)))}>
      <label>Task definition<select value={chosen} onChange={e => setChosen(e.target.value)}>{all.map(d => <option key={d} value={d}>{definition(d)}</option>)}<option value="">New definition</option></select></label>
      {!chosen && <label>Definition, in JSON<textarea required rows={12} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>}
      <p className="hint">Images are downloaded on first use. Images you built on this computer are used as they are.</p>
    </Dialog>
  )
}

function View({ c, reload }: { c: api.Cluster; reload: () => void }) {
  const [services, setServices] = useState<api.Service[]>([])
  const [tasks, setTasks] = useState<api.Task[] | null>(null)
  const [error, setError] = useState('')
  const [picked, setPicked] = useState('')
  const [dialog, setDialog] = useState<'run' | 'delete' | null>(null)
  const load = useCallback(() => {
    Promise.all([api.listServices(c.clusterName), api.listTasks(c.clusterName)]).then(([s, t]) => { setServices(s); setTasks(t); setError('') }, e => setError(message(e)))
  }, [c.clusterName])
  usePoll(load)
  const task = tasks?.find(t => t.taskArn === picked)
  return (
    <section className="agent" aria-label={c.clusterName}>
      <header>
        <div><h2>{c.clusterName}</h2><p className="hint key">{c.clusterArn}</p></div>
        <button className="primary" onClick={() => setDialog('run')}>Run a task</button>
        <button onClick={() => setDialog('delete')}>Delete cluster</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      <h3>Services</h3>
      {!services.length && <p className="hint">None. A service keeps a number of tasks running. Create one from your code, the AWS CLI or CDK.</p>}
      {services.map(s => <ServiceRow key={s.serviceArn} s={s} cluster={c.clusterName} load={load} />)}
      <h3>Tasks</h3>
      {tasks?.length === 0 && <p className="hint">None. Stopped tasks stay here for an hour.</p>}
      {!!tasks?.length && <div className="scrollx"><table className="plain"><thead><tr><th>Task</th><th>Definition</th><th>Status</th><th>Belongs to</th><th>Created</th></tr></thead>
        <tbody>{tasks.map(t => <tr key={t.taskArn} className={t === task ? 'selected' : undefined}>
          <td><button className="crumb" aria-expanded={t === task} onClick={() => setPicked(t === task ? '' : t.taskArn)}>{shortId(t.taskArn)}</button></td>
          <td>{definition(t.taskDefinitionArn)}</td><td className={tone(t.healthStatus === 'UNHEALTHY' || t.containers.some(x => !!x.exitCode), t.lastStatus === 'RUNNING')}>{t.lastStatus.toLowerCase()}</td><td>{t.group.replace(/^\w+:/, '')}</td><td>{day(t.createdAt)}</td></tr>)}</tbody></table></div>}
      {task && <TaskView key={task.taskArn} t={task} cluster={c.clusterName} load={load} />}
      {dialog === 'run' && <Run cluster={c.clusterName} onClose={() => setDialog(null)} onDone={t => { setPicked(t); load() }} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${c.clusterName}?`} action="Delete cluster" onClose={() => setDialog(null)} onSubmit={async () => { await api.deleteCluster(c.clusterName); reload() }}><p>Its services and tasks must be gone first.</p></Dialog>}
    </section>
  )
}

function ServiceRow({ s, cluster, load }: { s: api.Service; cluster: string; load: () => void }) {
  const [count, setCount] = useState(String(s.desiredCount))
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  useEffect(() => setCount(String(s.desiredCount)), [s.desiredCount])
  const change = async (c: Parameters<typeof api.changeService>[2]) => { try { setError(''); await api.changeService(cluster, s.serviceName, c); load() } catch (e) { setError(message(e)) } }
  const now = s.deployments[0]
  return (
    <details className="service">
      <summary><strong>{s.serviceName}</strong> <span className={tone(now?.rolloutState === 'FAILED', s.runningCount === s.desiredCount && s.deployments.length === 1)}>{s.runningCount} of {s.desiredCount} running{s.deployments.length > 1 && ', deploying'}</span> <span className="hint">{definition(s.taskDefinition)}</span></summary>
      <form className="inline" onSubmit={e => { e.preventDefault(); change({ desiredCount: Number(count) }) }}>
        <label className="count">Tasks to run<input type="number" min={0} max={20} required value={count} onChange={e => setCount(e.target.value)} /></label>
        <button>Change</button><button type="button" onClick={() => change({ forceNewDeployment: true })}>Replace all tasks</button><button type="button" onClick={() => setDeleting(true)}>Delete service</button>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      <ul className="events">{s.events.slice(0, 8).map(e => <li key={e.id}><span className="hint">{new Date(e.createdAt * 1000).toLocaleTimeString()}</span> {e.message}</li>)}</ul>
      {deleting && <Dialog danger title={`Delete ${s.serviceName}?`} action="Delete service" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteService(cluster, s.serviceName); load() }}><p>Its tasks are stopped too.</p></Dialog>}
    </details>
  )
}

function TaskView({ t, cluster, load }: { t: api.Task; cluster: string; load: () => void }) {
  const [shown, setShown] = useState(t.containers[0].name)
  const [out, setOut] = useState<{ logs: string; docker: string | null }>({ logs: '', docker: null })
  const [error, setError] = useState('')
  usePoll(useCallback(() => { api.containerOutput(t.taskArn, shown).then(o => { setOut(o); setError('') }, e => setError(message(e))) }, [t.taskArn, shown]))
  const live = t.lastStatus !== 'STOPPED'
  const shell = `docker exec -it ${out.docker} sh`
  return (
    <section className="result" aria-label={`Task ${shortId(t.taskArn)}`}>
      <div className="inline"><h3>Task {shortId(t.taskArn)}</h3>{live && <button onClick={() => api.stopTask(cluster, t.taskArn).then(load, e => setError(message(e)))}>Stop task</button>}</div>
      {t.stoppedReason && <p className={t.containers.every(c => !c.exitCode && !c.reason) ? 'hint' : 'error'}>{t.stoppedReason}</p>}
      <div className="scrollx"><table className="plain"><thead><tr><th>Container</th><th>Status</th><th>Health</th><th>Open</th><th>Image</th></tr></thead>
        <tbody>{t.containers.map(c => <tr key={c.name} className={c.name === shown ? 'selected' : undefined}>
          <td><button className="crumb" aria-pressed={c.name === shown} onClick={() => setShown(c.name)}>{c.name}</button></td>
          <td className={tone(!!c.exitCode || !!c.reason, c.lastStatus === 'RUNNING')}>{c.lastStatus.toLowerCase()}{c.exitCode !== undefined && `, exit code ${c.exitCode}`}</td>
          <td>{c.healthStatus === 'UNKNOWN' ? '' : c.healthStatus.toLowerCase()}</td>
          <td>{c.networkBindings.map(b => <a key={b.containerPort} href={`http://127.0.0.1:${b.hostPort}/`} target="_blank" rel="noreferrer">Port {b.containerPort}</a>)}</td><td>{c.image}</td></tr>)}</tbody></table></div>
      {error && <p className="error" role="alert">{error}</p>}
      <h3>Output of {shown}</h3>
      <pre className="log">{out.logs || 'No output yet.'}</pre>
      {live && out.docker && <p className="inline"><span>Open a shell in it:</span><code>{shell}</code><Copy text={shell} /></p>}
    </section>
  )
}
