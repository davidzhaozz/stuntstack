import { useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Arn, Browse, Code, Dialog, go, message, when } from './ui'

const statusText: Record<string, string> = { READY: 'Ready', CREATING: 'Getting the image', UPDATING: 'Updating', CREATE_FAILED: 'Failed', UPDATE_FAILED: 'Update failed' }

/** KEY=value lines, as in a .env file. */
function parseEnv(text: string) {
  const lines = text.split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'))
  const bad = lines.find(l => !/^[A-Za-z_][A-Za-z0-9_]*=/.test(l))
  if (bad) throw new Error(`"${bad}" should look like NAME=value`)
  return Object.fromEntries(lines.map(l => [l.slice(0, l.indexOf('=')), l.slice(l.indexOf('=') + 1)]))
}

export const AgentCore = ({ id }: { id: string }) => (
  <Browse title="Agents" path="agentcore" chosen={id} list={api.listRuntimes} idOf={r => r.agentRuntimeId} label={r => r.agentRuntimeName} note={r => `${statusText[r.status] ?? r.status}, version ${r.agentRuntimeVersion}`}
    create="Create agent" onCreate={(close, reload) => <Settings title="Create agent" onClose={close} onSave={async (name, image, env) => { const r = await api.createRuntime(name, image, env); reload(); go(`agentcore/${r.agentRuntimeId}`) }} />} empty="No agents yet. Create one from a container image on this computer.">
    {(r, reload) => <Agent id={r.agentRuntimeId} onChange={reload} />}
  </Browse>
)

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

  if (!r) return <section className="objects"><p className="error pad">{error}</p></section>
  return (
    <section className="agent" aria-label={r.agentRuntimeName}>
      <header>
        <div><h2>{r.agentRuntimeName}</h2><Arn text={r.agentRuntimeArn} /><p className="hint">Image {r.agentRuntimeArtifact.containerConfiguration.containerUri}, version {r.agentRuntimeVersion}</p></div>
        <button onClick={() => setDialog('edit')}>Update agent</button>
        <button className="remove" onClick={() => setDialog('delete')}>Delete agent</button>
      </header>
      {r.failureReason && <p className="error" role="alert">{r.failureReason}</p>}
      <div className="bench"><form onSubmit={run}>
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
      <div className="result"><h3>Answer</h3>
        {error && <p className="error log" role="alert">{error}</p>}
        {answer ? <Code aria-label="Answer" text={answer} /> : !error && <p className="hint">{busy ? 'Working on it.' : 'Run the agent to see its answer here.'}</p>}</div></div>
      {active && <><h3>Output from the container</h3><pre aria-label="Container output">{logs || 'Nothing yet'}</pre></>}
      {dialog === 'edit' && <Settings title="Update agent" current={r} onClose={() => setDialog('')} onSave={async (_, image, env) => { await api.updateRuntime(id, image, env); onChange() }} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${r.agentRuntimeName}?`} action="Delete agent" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteRuntime(id); onChange() }}>
        <p>Its sessions will be stopped. The container image stays on your computer.</p>
      </Dialog>}
    </section>
  )
}
