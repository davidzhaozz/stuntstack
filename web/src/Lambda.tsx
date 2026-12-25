import { useCallback, useEffect, useState } from 'react'
import * as api from './api'
import { Arn, Browse, Code, Copy, Dialog, Link, lastPart, message, open, usePoll } from './ui'

const samples: Record<string, string> = {
  'python3.13': 'def handler(event, context):\n    print("called with", event)\n    return {"hello": event.get("name", "world")}\n',
  'nodejs22.x': 'export const handler = async event => {\n  console.log("called with", event)\n  return { hello: event.name ?? "world" }\n}\n',
}
const names: Record<string, string> = { 'python3.13': 'Python 3.13', 'nodejs22.x': 'Node.js 22' }

export const Lambda = ({ name }: { name: string }) => (
  <Browse title="Functions" path="lambda" chosen={name} list={api.listFunctions} idOf={f => f.FunctionName} label={f => f.FunctionName} note={f => f.Runtime ?? 'Container image'}
    create="Create function" onCreate={(close, reload) => <Create onClose={close} onDone={n => { reload(); open('lambda', n) }} />} empty="No functions yet. Create one here, or deploy one with the AWS SDK or CLI.">
    {(f, reload) => <View f={f} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [runtime, setRuntime] = useState('python3.13')
  const [code, setCode] = useState(samples[runtime])
  return (
    <Dialog title="Create function" action="Create function" onClose={onClose} onSubmit={async () => { await api.createFunction(name, runtime, code); onDone(name) }}>
      <label>Name<input autoFocus required pattern="[A-Za-z0-9_\-]{1,64}" title="Letters, numbers, hyphens and underscores" value={name} onChange={e => setName(e.target.value)} placeholder="my-function" /></label>
      <label>Language<select value={runtime} onChange={e => { if (code === samples[runtime]) setCode(samples[e.target.value]); setRuntime(e.target.value) }}>{Object.entries(names).map(([k, v]) => <option key={k} value={k}>{v}</option>)}</select></label>
      <label>Code<textarea required rows={9} value={code} onChange={e => setCode(e.target.value)} spellCheck={false} /></label>
      <p className="hint">The first function in a language downloads its runtime, about 200 to 700 MB.</p>
    </Dialog>
  )
}

function View({ f, reload }: { f: api.Fn; reload: () => void }) {
  const [detail, setDetail] = useState<Awaited<ReturnType<typeof api.functionDetail>> | null>(null)
  const [event, setEvent] = useState('{}')
  const [ran, setRan] = useState<api.Ran | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [count, setCount] = useState({ running: 0, idle: 0 })
  const [deleting, setDeleting] = useState(false)
  useEffect(() => { api.functionDetail(f.FunctionName).then(setDetail, e => setError(message(e))) }, [f.FunctionName, f.LastModified])
  usePoll(useCallback(() => { api.functionStatus().then(s => setCount(s[f.FunctionArn] ?? { running: 0, idle: 0 }), () => {}) }, [f.FunctionArn]))
  const run = async (e: React.FormEvent) => {
    e.preventDefault()
    setBusy(true); setError(''); setRan(null)
    try { setRan(await api.invokeFunction(f.FunctionName, event)) } catch (e) { setError(message(e)) }
    setBusy(false)
  }
  const env = Object.entries(f.Environment?.Variables ?? {})
  return (
    <section className="agent" aria-label={f.FunctionName}>
      <header>
        <div><h2>{f.FunctionName}</h2><Arn text={f.FunctionArn} /></div>
        <Link to={`logs/${encodeURIComponent(f.LoggingConfig?.LogGroup ?? `/aws/lambda/${f.FunctionName}`)}`} className="button">Logs</Link>
        {detail?.download && <a className="button" href={detail.download}>Download code</a>}
        <button className="remove" onClick={() => setDeleting(true)}>Delete function</button>
      </header>
      {f.Description && <p>{f.Description}</p>}
      {f.State !== 'Active' && <p className={f.State === 'Failed' ? 'error' : 'hint'}>{f.State === 'Pending' ? 'Getting ready. The runtime may still be downloading.' : f.StateReason ?? f.State}</p>}
      <div className="bench"><form onSubmit={run}>
        <label>Event to send, in JSON<textarea rows={5} value={event} onChange={e => setEvent(e.target.value)} spellCheck={false} /></label>
        <div className="inline"><button className="primary" disabled={busy}>{busy ? 'Running' : 'Run function'}</button><span className="hint">{count.running + count.idle ? `${count.running} running, ${count.idle} waiting for the next call` : 'Nothing running'}</span></div>
      </form>
      <div className="result" role="status"><h3>Result</h3>
        {error && <p className="error" role="alert">{error}</p>}
        {!ran && !error && <p className="hint">{busy ? 'Working on it.' : 'Run the function to see its answer and log here.'}</p>}
        {ran && <><p className={ran.ok ? 'good' : 'error'}>{ran.ok ? `Finished in ${ran.ms} ms` : `Failed after ${ran.ms} ms`}</p>
          <Code text={ran.answer} />
          <h3>Log</h3><pre className="log">{ran.log}</pre></>}
      </div></div>
      <h3>Settings</h3>
      <dl className="pair">
        {[['Runtime', f.Runtime ?? 'Container image'], ['Starts at', f.Handler ?? detail?.image ?? ''], ['Memory', `${f.MemorySize} MB`], ['Time limit', `${f.Timeout} s`]].map(([k, v]) => <div key={k}><dt>{k}</dt><dd>{v}</dd></div>)}
      </dl>
      {env.length > 0 && <><h3>Environment</h3><div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody>{env.map(([k, v]) => <tr key={k}><td>{k}</td><td><code>{v}</code></td></tr>)}</tbody></table></div></>}
      {detail && <><h3>Triggers</h3>
        {!detail.triggers.length && !detail.urls.length && <p className="hint">No queue, stream or URL. Topics, rules, buckets and APIs show their functions on their own pages.</p>}
        <ul>{detail.urls.map(u => <li key={u} className="inline"><code>{u}</code><Copy text={u} /></li>)}
          {detail.triggers.map(t => <li key={t.UUID}>{t.EventSourceArn.split(':')[2]} {t.EventSourceArn.includes('/stream/') ? t.EventSourceArn.split('/')[1] : lastPart(t.EventSourceArn)} <span className="hint">{t.State === 'Enabled' ? 'on' : t.State}, up to {t.BatchSize} at a time{t.LastProcessingResult && t.LastProcessingResult !== 'OK' && `, last result: ${t.LastProcessingResult}`}</span></li>)}</ul></>}
      {deleting && <Dialog danger title={`Delete ${f.FunctionName}?`} action="Delete function" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteFunction(f.FunctionName); reload() }}><p>Its versions and triggers are deleted too. Its logs stay.</p></Dialog>}
    </section>
  )
}
