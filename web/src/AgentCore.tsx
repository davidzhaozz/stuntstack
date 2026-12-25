import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Dialog, Link, go, message, when } from './ui'

const statusText: Record<string, string> = { READY: 'Ready', CREATING: 'Getting the image', UPDATING: 'Updating', CREATE_FAILED: 'Failed', UPDATE_FAILED: 'Update failed' }

/** KEY=value lines, as in a .env file. */
function parseEnv(text: string) {
  const lines = text.split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'))
  const bad = lines.find(l => !/^[A-Za-z_][A-Za-z0-9_]*=/.test(l))
  if (bad) throw new Error(`"${bad}" should look like NAME=value`)
  return Object.fromEntries(lines.map(l => [l.slice(0, l.indexOf('=')), l.slice(l.indexOf('=') + 1)]))
}

export function AgentCore({ id }: { id: string }) {
  const [list, setList] = useState<api.Runtime[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const load = useCallback(() => api.listRuntimes().then(l => { setList(l); setError('') }, e => setError(message(e))), [])
  useEffect(() => { load(); const t = setInterval(load, 3000); return () => clearInterval(t) }, [load, id])
  return (
    <div className="split">
      <section className="buckets" aria-label="Agents">
        <header><h1>Agents</h1><button className="primary" onClick={() => setCreating(true)}>Create agent</button></header>
        {error && <p className="error" role="alert">{error}</p>}
        {list?.length === 0 && <p className="hint">No agents yet. Create one from a container image on this computer.</p>}
        <ul>{list?.map(r => (
          <li key={r.agentRuntimeId}><Link to={`agentcore/${r.agentRuntimeId}`} aria-current={r.agentRuntimeId === id ? 'page' : undefined}>
            <strong>{r.agentRuntimeName}</strong><span>{statusText[r.status] ?? r.status}, version {r.agentRuntimeVersion}</span>
          </Link></li>
        ))}</ul>
      </section>
      {id ? <Agent key={id} id={id} onChange={load} /> : <section className="blank"><p>Choose an agent to run it and see its output.</p></section>}
      {creating && <Settings title="Create agent" onClose={() => setCreating(false)} onSave={async (name, image, env) => { const r = await api.createRuntime(name, image, env); await load(); go(`agentcore/${r.agentRuntimeId}`) }} />}
    </div>
  )
}

function Settings({ title, current, onClose, onSave }: { title: string; current?: api.RuntimeDetail; onClose: () => void; onSave: (name: string, image: string, env: Record<string, string>) => Promise<unknown> }) {
  const [name, setName] = useState(current?.agentRuntimeName ?? '')
  const [image, setImage] = useState(current?.agentRuntimeArtifact.containerConfiguration.containerUri ?? '')
  const [env, setEnv] = useState(Object.entries(current?.environmentVariables ?? {}).map(([k, v]) => `${k}=${v}`).join('\n'))
  return (
    <Dialog title={title} action={title} onClose={onClose} onSubmit={async () => onSave(name, image, parseEnv(env))}>
      {!current && <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="my_agent" /></label>}
      <label>Container image<input required value={image} onChange={e => setImage(e.target.value)} placeholder="my-agent:latest" /></label>
      <label>Environment variables<textarea rows={4} value={env} onChange={e => setEnv(e.target.value)} placeholder="NAME=value" /></label>
      <p className="hint">The local AWS address and credentials are added for you.</p>
    </Dialog>
  )
}

function Agent({ id, onChange }: { id: string; onChange: () => void }) {
  const [r, setR] = useState<api.RuntimeDetail | null>(null)
  const [sessions, setSessions] = useState<api.Session[]>([])
  const [session, setSession] = useState(() => crypto.randomUUID() as string)
  const [payload, setPayload] = useState('{"prompt": "Hello"}')
  const [answer, setAnswer] = useState('')
  const [logs, setLogs] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'edit' | 'delete'>('')
  const active = sessions.some(s => s.id === session)

  useEffect(() => {
    let current = true
    const load = () => Promise.all([api.getRuntime(id), api.listSessions()]).then(
      ([a, s]) => { if (current) { setR(a); setSessions(s.filter(x => x.runtime === id)) } }, e => { if (current) setError(message(e)) })
    load()
    const t = setInterval(load, 2000)
    return () => { current = false; clearInterval(t) }
  }, [id])
  useEffect(() => {
    if (!active) return
    const load = () => api.sessionLogs(id, session).then(setLogs, () => {})
    load()
    const t = setInterval(load, 2000)
    return () => clearInterval(t)
  }, [id, session, active])

  async function run(e: FormEvent) {
    e.preventDefault()
    setBusy(true)
    setError('')
    setAnswer('')
    try {
      const body = (await api.invokeRuntime(r!.agentRuntimeArn, session, payload)).body!.pipeThrough(new TextDecoderStream()).getReader()
      for (let part = await body.read(); !part.done; part = await body.read()) { const text = part.value; setAnswer(a => a + text) }
    } catch (e) { setError(message(e)) }
    setBusy(false)
  }
  const pretty = () => { try { return JSON.stringify(JSON.parse(answer), null, 2) } catch { return answer } }

  if (!r) return <section className="objects"><p className="error pad">{error}</p></section>
  return (
    <section className="agent" aria-label={r.agentRuntimeName}>
      <header>
        <div><h2>{r.agentRuntimeName}</h2><p className="hint key">{r.agentRuntimeArtifact.containerConfiguration.containerUri}, version {r.agentRuntimeVersion}</p></div>
        <button onClick={() => setDialog('edit')}>Update agent</button>
        <button onClick={() => setDialog('delete')}>Delete agent</button>
      </header>
      {r.failureReason && <p className="error" role="alert">{r.failureReason}</p>}
      <details><summary>ARN, for your code</summary><p className="key">{r.agentRuntimeArn}</p></details>
      <form onSubmit={run}>
        <label>Session
          <span className="inline">
            <select value={session} onChange={e => { setSession(e.target.value); setLogs(''); setAnswer('') }}>
              {!active && <option value={session}>New session</option>}
              {sessions.map(s => <option key={s.id} value={s.id}>{s.id}, started {when(s.started)}{s.busy ? ', working' : ''}</option>)}
            </select>
            {active && <button type="button" onClick={() => { setSession(crypto.randomUUID()); setLogs(''); setAnswer('') }}>New session</button>}
            {active && <button type="button" onClick={() => api.stopSession(id, session).then(() => { setSession(crypto.randomUUID()); setLogs('') }, e => setError(message(e)))}>Stop session</button>}
          </span>
        </label>
        <label>Payload<textarea rows={4} value={payload} onChange={e => setPayload(e.target.value)} spellCheck={false} /></label>
        <div className="inline"><button className="primary" disabled={busy || r.status !== 'READY'}>{busy ? 'Running' : 'Run agent'}</button>{r.status !== 'READY' && <span className="hint">{statusText[r.status]}</span>}</div>
      </form>
      {error && <p className="error log" role="alert">{error}</p>}
      {answer && <><h3>Answer</h3><pre aria-label="Answer">{pretty()}</pre></>}
      {active && <><h3>Output from the container</h3><pre aria-label="Container output">{logs || 'Nothing yet'}</pre></>}
      {dialog === 'edit' && <Settings title="Update agent" current={r} onClose={() => setDialog('')} onSave={async (_, image, env) => { await api.updateRuntime(id, image, env); onChange() }} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${r.agentRuntimeName}?`} action="Delete agent" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteRuntime(id); onChange(); go('agentcore') }}>
        <p>Its sessions will be stopped. The container image stays on your computer.</p>
      </Dialog>}
    </section>
  )
}
