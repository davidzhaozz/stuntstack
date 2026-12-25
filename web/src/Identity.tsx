import { useCallback, useState } from 'react'
import * as api from './api'
import { Copy, Dialog, day, message, usePoll } from './ui'

export function Identity() {
  const [providers, setProviders] = useState<api.Provider[] | null>(null)
  const [workloads, setWorkloads] = useState<api.Workload[]>([])
  const [grants, setGrants] = useState<api.Grant[]>([])
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'key' | 'oauth' | api.Provider | api.Workload>('')
  const load = useCallback(() => { Promise.all([api.listProviders(), api.listWorkloads(), api.listGrants()]).then(([p, w, g]) => { setProviders(p); setWorkloads(w); setGrants(g); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  const close = () => setDialog('')
  return (
    <div className="page wide">
      <h1>AgentCore Identity</h1>
      <p className="lede">Keys and sign-ins your agents use for other services, and the identities that may use them.</p>
      {error && <p className="error" role="alert">{error}</p>}
      <section className="result" aria-label="Credential providers">
        <div className="inline"><h2>Credential providers</h2><button onClick={() => setDialog('key')}>Add API key</button><button onClick={() => setDialog('oauth')}>Add OAuth provider</button></div>
        {providers?.length === 0 && <p className="hint">None yet. Add an API key or an OAuth provider here or from your code.</p>}
        {!!providers?.length && <div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Kind</th><th>Callback address to register</th><th>Changed</th><th></th></tr></thead><tbody>
          {providers.map(p => <tr key={p.credentialProviderArn}><td>{p.name}</td><td>{p.credentialProviderVendor?.replace(/Oauth2$/, ' OAuth') ?? 'API key'}</td><td>{p.callbackUrl && <span className="inline"><span className="cut" title={p.callbackUrl}>{p.callbackUrl}</span><Copy text={p.callbackUrl} /></span>}</td><td>{day(p.lastUpdatedTime)}</td><td><button className="small" onClick={() => setDialog(p)}>Delete</button></td></tr>)}
        </tbody></table></div>}
      </section>
      <section className="result" aria-label="Stored access">
        <h2>Stored access</h2>
        {!grants.length && <p className="hint">No tokens yet. They appear here when an agent gets one, or a user signs in for it.</p>}
        {!!grants.length && <div className="scrollx"><table className="plain"><thead><tr><th>Provider</th><th>Used by</th><th>For</th><th>Scopes</th><th>Works until</th><th></th></tr></thead><tbody>
          {grants.map(g => <tr key={g.key}><td>{g.provider}</td><td>{g.workload}</td><td>{g.user ?? 'The agent itself'}</td><td>{g.scopes}</td><td>{g.expires ? day(g.expires / 1000) : 'No end'}</td><td><button className="small" onClick={() => api.revoke(g.key).then(load, e => setError(message(e)))}>Forget</button></td></tr>)}
        </tbody></table></div>}
      </section>
      <section className="result" aria-label="Workload identities">
        <h2>Workload identities</h2>
        {!workloads.length && <p className="hint">None yet. Every agent and gateway gets one when it is created.</p>}
        {!!workloads.length && <div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Addresses users may return to after signing in</th><th></th></tr></thead><tbody>
          {workloads.map(w => <tr key={w.name}><td>{w.name}</td><td>{w.allowedResourceOauth2ReturnUrls.join(', ') || <span className="hint">None</span>}</td><td><button className="small" onClick={() => setDialog(w)}>Change</button></td></tr>)}
        </tbody></table></div>}
      </section>
      {dialog === 'key' && <AddKey onClose={close} onDone={load} />}
      {dialog === 'oauth' && <AddOauth onClose={close} onDone={load} />}
      {typeof dialog === 'object' && 'credentialProviderArn' in dialog && <Dialog danger title={`Delete ${dialog.name}?`} action="Delete provider" onClose={close} onSubmit={async () => { await api.deleteProvider(dialog); load() }}><p>Its secret and stored tokens are deleted too. This cannot be undone.</p></Dialog>}
      {typeof dialog === 'object' && 'workloadIdentityArn' in dialog && <ReturnUrls w={dialog} onClose={close} onDone={load} />}
    </div>
  )
}

type Closing = { onClose: () => void; onDone: () => void }
function AddKey({ onClose, onDone }: Closing) {
  const [name, setName] = useState('')
  const [key, setKey] = useState('')
  return <Dialog title="Add API key" action="Add API key" onClose={onClose} onSubmit={async () => { await api.createKeyProvider(name, key); onDone() }}>
    <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="weather-service" /></label>
    <label>API key<input required type="password" autoComplete="off" value={key} onChange={e => setKey(e.target.value)} /></label>
  </Dialog>
}
function AddOauth({ onClose, onDone }: Closing) {
  const [v, setV] = useState({ name: '', url: '', id: '', secret: '' })
  const set = (k: keyof typeof v) => (e: { target: { value: string } }) => setV({ ...v, [k]: e.target.value })
  return <Dialog title="Add OAuth provider" action="Add OAuth provider" onClose={onClose} onSubmit={async () => { await api.createOauthProvider(v.name, v.url, v.id, v.secret); onDone() }}>
    <label>Name<input autoFocus required value={v.name} onChange={set('name')} placeholder="company-login" /></label>
    <label>Discovery address<input required type="url" value={v.url} onChange={set('url')} placeholder="https://.../.well-known/openid-configuration" /></label>
    <label>Client ID<input required value={v.id} onChange={set('id')} /></label>
    <label>Client secret<input required type="password" autoComplete="off" value={v.secret} onChange={set('secret')} /></label>
  </Dialog>
}
function ReturnUrls({ w, onClose, onDone }: { w: api.Workload } & Closing) {
  const [text, setText] = useState(w.allowedResourceOauth2ReturnUrls.join('\n'))
  return <Dialog title={`Return addresses of ${w.name}`} action="Save addresses" onClose={onClose} onSubmit={async () => { await api.saveReturnUrls(w.name, text.split('\n').map(l => l.trim()).filter(Boolean)); onDone() }}>
    <label>One address on each line<textarea autoFocus rows={4} value={text} onChange={e => setText(e.target.value)} spellCheck={false} placeholder="http://localhost:3000/signed-in" /></label>
  </Dialog>
}
