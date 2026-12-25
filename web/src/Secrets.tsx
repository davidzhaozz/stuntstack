import { useCallback, useEffect, useState } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, day, message, open } from './ui'

function ValueForm({ title, action, value = '', onClose, onSave }: { title: string; action: string; value?: string; onClose: () => void; onSave: (v: string) => Promise<unknown> }) {
  const [text, setText] = useState(value)
  return <Dialog title={title} action={action} onClose={onClose} onSubmit={() => onSave(text)}><label>Value<textarea autoFocus required rows={6} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label></Dialog>
}

export const Secrets = ({ name }: { name: string }) => (
  <Browse title="Secrets" path="secrets" chosen={name} list={api.listSecrets} idOf={s => s.Name} label={s => s.Name} note={s => (s.DeletedDate ? 'Waiting to be deleted' : `Changed ${day(s.LastChangedDate)}`)}
    create="Create secret" onCreate={(close, reload) => <CreateSecret onClose={close} onDone={n => { reload(); open('secrets', n) }} />} empty="No secrets yet. Create one here or from your code." choose="Choose a secret to see its value.">
    {(s, reload) => <SecretView secret={s} reload={reload} />}
  </Browse>
)

function CreateSecret({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [value, setValue] = useState('')
  const [about, setAbout] = useState('')
  return (
    <Dialog title="Create secret" action="Create secret" onClose={onClose} onSubmit={async () => { await api.createSecret(name, value, about); onDone(name) }}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="my-app/database" /></label>
      <label>Value<textarea required rows={5} value={value} onChange={e => setValue(e.target.value)} spellCheck={false} placeholder={'{"username": "app", "password": "..."}'} /></label>
      <label>Description, optional<input value={about} onChange={e => setAbout(e.target.value)} /></label>
    </Dialog>
  )
}

function SecretView({ secret: s, reload }: { secret: api.Secret; reload: () => void }) {
  const [value, setValue] = useState<string | null>(null)
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'edit' | 'delete'>('')
  const [now, setNow] = useState(false)
  // Hide a shown value once it is out of date or deleted.
  useEffect(() => setValue(null), [s.LastChangedDate, s.DeletedDate])
  const read = () => api.readSecret(s.Name)
  return (
    <section className="agent" aria-label={s.Name}>
      <header>
        <div><h2>{s.Name}</h2><p className="hint key">{s.ARN}</p></div>
        {s.DeletedDate ? <button className="primary" onClick={() => api.restoreSecret(s.Name).then(reload, e => setError(message(e)))}>Restore secret</button> : <>
          <button onClick={() => read().then(v => { setValue(v); setDialog('edit') }, e => setError(message(e)))}>Change value</button>
          <button onClick={() => setDialog('delete')}>Delete secret</button></>}
      </header>
      {s.Description && <p>{s.Description}</p>}
      {error && <p className="error" role="alert">{error}</p>}
      {s.DeletedDate ? <p>Your code cannot read this secret, because it is waiting to be deleted.</p> : value === null
        ? <div><button onClick={() => read().then(setValue, e => setError(message(e)))}>Show value</button></div>
        : <section className="sample"><header><h3>Value</h3><span className="inline"><Copy text={value} /><button className="small" onClick={() => setValue(null)}>Hide</button></span></header><pre>{value}</pre></section>}
      <h3>Versions</h3>
      <ul>{Object.entries(s.SecretVersionsToStages).map(([id, stages]) => <li key={id} className="key">{id} <span className="hint">{stages.join(', ')}</span></li>)}</ul>
      {dialog === 'edit' && <ValueForm title="Change value" action="Save value" value={value ?? ''} onClose={() => setDialog('')} onSave={async v => { await api.writeSecret(s.Name, v); reload() }} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${s.Name}?`} action="Delete secret" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteSecret(s.Name, now); reload() }}>
        <p>It can be restored for 30 days.</p>
        <label className="check"><input type="checkbox" checked={now} onChange={e => setNow(e.target.checked)} />Delete it now instead, with no way back</label>
      </Dialog>}
    </section>
  )
}

const typeNames: Record<string, string> = { String: 'Text', StringList: 'List, separated by commas', SecureString: 'Encrypted text' }

export const Parameters = ({ name }: { name: string }) => (
  <Browse title="Parameters" path="parameters" chosen={name} list={api.listParameters} idOf={p => p.Name} label={p => p.Name} note={p => `${typeNames[p.Type]}, version ${p.Version}`}
    create="Create parameter" onCreate={(close, reload) => <CreateParameter onClose={close} onDone={n => { reload(); open('parameters', n) }} />} empty="No parameters yet. Create one here or from your code." choose="Choose a parameter to see its value and history.">
    {(p, reload) => <ParameterView parameter={p} reload={reload} />}
  </Browse>
)

function CreateParameter({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [type, setType] = useState('String')
  const [value, setValue] = useState('')
  return (
    <Dialog title="Create parameter" action="Create parameter" onClose={onClose} onSubmit={async () => { await api.putParameter(name, value, type); onDone(name) }}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="/my-app/api-url" /></label>
      <label>Type<select value={type} onChange={e => setType(e.target.value)}>{Object.entries(typeNames).map(([k, v]) => <option key={k} value={k}>{v}</option>)}</select></label>
      <label>Value<textarea required rows={3} value={value} onChange={e => setValue(e.target.value)} spellCheck={false} /></label>
    </Dialog>
  )
}

function ParameterView({ parameter: p, reload }: { parameter: api.Parameter; reload: () => void }) {
  const [history, setHistory] = useState<api.ParameterVersion[]>([])
  const [shown, setShown] = useState(p.Type !== 'SecureString')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'edit' | 'delete'>('')
  const load = useCallback(() => { api.parameterHistory(p.Name).then(h => setHistory(h.reverse()), e => setError(message(e))) }, [p.Name])
  useEffect(load, [load, p.Version])
  return (
    <section className="agent" aria-label={p.Name}>
      <header>
        <div><h2>{p.Name}</h2><p className="hint">{typeNames[p.Type]}</p></div>
        <button disabled={!history.length} onClick={() => setDialog('edit')}>Change value</button>
        <button onClick={() => setDialog('delete')}>Delete parameter</button>
      </header>
      {p.Description && <p>{p.Description}</p>}
      {error && <p className="error" role="alert">{error}</p>}
      {!shown && <div><button onClick={() => setShown(true)}>Show values</button></div>}
      <div className="scrollx"><table className="plain"><thead><tr><th>Value</th><th>Version</th><th>Changed</th></tr></thead><tbody>
        {history.map(v => <tr key={v.Version}><td>{shown ? <pre className="cell">{v.Value}</pre> : <span className="hint">Hidden</span>}</td><td>{v.Version}{v.Labels.length > 0 && <span className="hint"> {v.Labels.join(', ')}</span>}</td><td>{day(v.LastModifiedDate)}</td></tr>)}
      </tbody></table></div>
      {dialog === 'edit' && <ValueForm title="Change value" action="Save value" value={history[0].Value} onClose={() => setDialog('')} onSave={async v => { await api.putParameter(p.Name, v); reload() }} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${p.Name}?`} action="Delete parameter" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteParameter(p.Name); reload() }}><p>All its versions are deleted too. This cannot be undone.</p></Dialog>}
    </section>
  )
}
