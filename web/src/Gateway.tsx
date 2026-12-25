import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { tidy } from './Lambda'
import { Browse, Copy, Dialog, message, usePoll } from './ui'

export const Gateway = ({ id }: { id: string }) => (
  <Browse title="APIs" path="apigateway" chosen={id} list={api.listApis} idOf={a => a.id} label={a => a.name} note={a => `${a.kind} API`}
    empty="No APIs yet. Create one from your code, the AWS CLI or CDK." choose="Choose an API to see its routes and try them.">
    {(a, reload) => <View a={a} reload={reload} />}
  </Browse>
)

function View({ a, reload }: { a: api.HttpApi; reload: () => void }) {
  const [detail, setDetail] = useState<api.ApiDetail | null>(null)
  const [calls, setCalls] = useState<api.ApiCall[]>([])
  const [stage, setStage] = useState('')
  const [method, setMethod] = useState('GET')
  const [path, setPath] = useState('/')
  const [body, setBody] = useState('')
  const [got, setGot] = useState<Awaited<ReturnType<typeof api.tryApi>> | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  useEffect(() => { api.apiDetail(a).then(d => { setDetail(d); setStage(d.stages[0] ?? '') }, e => setError(message(e))) }, [a.id])
  usePoll(useCallback(() => { api.apiCalls().then(c => setCalls(c.filter(c => c.api === a.id)), () => {}) }, [a.id]))
  const base = a.url + (stage && stage !== '$default' ? `/${stage}` : '')
  const send = async (e: FormEvent) => {
    e.preventDefault()
    setBusy(true); setError(''); setGot(null)
    try { setGot(await api.tryApi(base + (path.startsWith('/') ? path : `/${path}`), method, method === 'GET' || method === 'HEAD' ? '' : body)) } catch (e) { setError(message(e)) }
    setBusy(false)
  }
  return (
    <section className="agent" aria-label={a.name}>
      <header>
        <div><h2>{a.name}</h2><p className="hint">{a.kind} API {a.id}</p></div>
        <button onClick={() => setDeleting(true)}>Delete API</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      {detail && !detail.stages.length && <p>This API has no stage yet, so it cannot be called. Deploy it to a stage first.</p>}
      {stage && <p className="inline"><code>{base}</code><Copy text={base} /></p>}
      {stage && a.kind !== 'WebSocket' && <form onSubmit={send}>
        <h3>Try it</h3>
        <div className="inline request">
          {detail!.stages.length > 1 && <select aria-label="Stage" value={stage} onChange={e => setStage(e.target.value)}>{detail!.stages.map(s => <option key={s}>{s}</option>)}</select>}
          <select aria-label="Method" value={method} onChange={e => setMethod(e.target.value)}>{['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD'].map(m => <option key={m}>{m}</option>)}</select>
          <input aria-label="Path" value={path} onChange={e => setPath(e.target.value)} spellCheck={false} /><button className="primary" disabled={busy}>{busy ? 'Sending' : 'Send request'}</button>
        </div>
        {method !== 'GET' && method !== 'HEAD' && <label>Body<textarea rows={4} value={body} onChange={e => setBody(e.target.value)} spellCheck={false} placeholder="{}" /></label>}
      </form>}
      {got && <div role="status" className="result"><p className={got.status < 400 ? 'good' : 'error'}>Status {got.status}</p><pre>{tidy(got.body)}</pre><details><summary>Headers</summary><pre>{got.headers}</pre></details></div>}
      <h3>Routes</h3>
      {detail && (detail.routes.length ? <div className="scrollx"><table className="plain"><thead><tr><th>Route</th><th>Goes to</th><th>Access</th></tr></thead><tbody>
        {detail.routes.map(r => <tr key={`${r.method} ${r.path}`}><td>{r.path.startsWith('/') && a.kind !== 'WebSocket' ? <button className="row" onClick={() => { setPath(r.path); setMethod(r.method === 'ANY' || r.method === 'OPTIONS' ? 'GET' : r.method) }}><strong>{r.method}</strong> {r.path}</button> : r.path}</td><td>{r.to}</td><td>{r.access}</td></tr>)}
      </tbody></table></div> : <p className="hint">No routes yet.</p>)}
      {a.kind !== 'WebSocket' && <><h3>Recent requests</h3>
        {calls.length ? <div className="scrollx"><table className="plain"><thead><tr><th>Request</th><th>Status</th><th>Took</th><th>Time</th></tr></thead><tbody>
          {calls.map(c => <tr key={c.id}><td>{c.method} {c.path}</td><td className={c.status < 400 ? '' : 'error'}>{c.status}</td><td>{c.ms} ms</td><td>{new Date(c.at).toLocaleTimeString()}</td></tr>)}
        </tbody></table></div> : <p className="hint">None since the emulator started.</p>}</>}
      {deleting && <Dialog danger title={`Delete ${a.name}?`} action="Delete API" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteApi(a); reload() }}><p>Its routes and stages are deleted too. The functions behind it stay.</p></Dialog>}
    </section>
  )
}
