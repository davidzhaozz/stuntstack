import { useCallback, useEffect, useState } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, message, open } from './ui'

const trust = { Version: '2012-10-17', Statement: [{ Effect: 'Allow', Principal: { Service: 'lambda.amazonaws.com' }, Action: 'sts:AssumeRole' }] }
const policy = { Version: '2012-10-17', Statement: [{ Effect: 'Allow', Action: 's3:GetObject', Resource: '*' }] }
const starts = { Role: trust, Policy: policy, User: null }

export const Iam = ({ arn }: { arn: string }) => (
  <Browse title="Access" path="iam" chosen={arn} list={api.listIdentities} idOf={i => i.arn} label={i => i.name} note={i => i.kind}
    create="Create" onCreate={(close, reload) => <Create onClose={close} onDone={(k, n) => { reload(); open('iam', `arn:aws:iam::000000000000:${k.toLowerCase()}/${n}`) }} />} empty="No roles, users or policies yet." choose="Permissions are saved but not enforced: every request is allowed.">
    {(i, reload) => <Detail i={i} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (kind: string, name: string) => void }) {
  const [kind, setKind] = useState<api.Identity['kind']>('Role')
  const [name, setName] = useState('')
  const [text, setText] = useState(JSON.stringify(trust, null, 2))
  return (
    <Dialog title="Create a role, user or policy" action="Create" onClose={onClose} onSubmit={async () => { await api.createIdentity(kind, name, text); onDone(kind, name) }}>
      <label>Kind<select value={kind} onChange={e => { const k = e.target.value as api.Identity['kind']; setKind(k); setText(JSON.stringify(starts[k], null, 2)) }}><option>Role</option><option>User</option><option>Policy</option></select></label>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} /></label>
      {kind !== 'User' && <label>{kind === 'Role' ? 'Who may use the role' : 'Permissions'}<textarea rows={12} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>}
    </Dialog>
  )
}

function Detail({ i, reload }: { i: api.Identity; reload: () => void }) {
  const [access, setAccess] = useState<api.Access | null>(null)
  const [text, setText] = useState('')
  const [error, setError] = useState('')
  const [arn, setArn] = useState('')
  const [made, setMade] = useState<{ id: string; secret: string } | null>(null)
  const [dialog, setDialog] = useState<'' | 'attach' | 'delete'>('')
  const { kind, name } = i
  const load = useCallback(() => {
    const p = kind === 'Policy' ? api.policyText(i.arn).then(setText) : api.getAccess({ kind, name } as api.Identity).then(setAccess)
    p.then(() => setError(''), e => setError(message(e)))
  }, [kind, name, i.arn])
  useEffect(load, [load])
  const attempt = (p: Promise<unknown>) => { p.then(load, e => setError(message(e))) }
  return (
    <section className="agent" aria-label={name}>
      <header>
        <div><h2>{name}</h2><p className="hint key">{i.arn}</p></div>
        <Copy text={i.arn} />
        {kind === 'User' && <button onClick={() => attempt(api.createAccessKey(name).then(setMade))}>Create access key</button>}
        {kind !== 'Policy' && <button onClick={() => setDialog('attach')}>Attach policy</button>}
        <button onClick={() => setDialog('delete')}>Delete {kind.toLowerCase()}</button>
      </header>
      {i.description && <p>{i.description}</p>}
      {error && <p className="error" role="alert">{error}</p>}
      {made && <div><p>The secret is shown only once.</p><pre>{`AWS_ACCESS_KEY_ID=${made.id}\nAWS_SECRET_ACCESS_KEY=${made.secret}`}</pre></div>}
      {i.document && <><h3>Who may use it</h3><pre>{i.document}</pre></>}
      {text && <><h3>Permissions</h3><pre>{text}</pre></>}
      {access && <>
        <h3>Policies</h3>
        {access.attached.length + access.inline.length === 0 && <p className="hint">None. On AWS it would have no permissions.</p>}
        <ul className="versions">{access.attached.map(p => <li key={p.arn}><span>{p.name}<small className="key">{p.arn}</small></span><button className="small" onClick={() => attempt(api.attachPolicy(i, p.arn, false))}>Detach</button></li>)}</ul>
        {access.inline.map(p => <details key={p.name}><summary>{p.name}</summary><pre>{p.document}</pre></details>)}
        {access.keys.length > 0 && <><h3>Access keys</h3><ul>{access.keys.map(k => <li key={k}>{k}</li>)}</ul></>}
      </>}
      {dialog === 'attach' && <Dialog title="Attach policy" action="Attach policy" onClose={() => setDialog('')} onSubmit={async () => { await api.attachPolicy(i, arn, true); load() }}><label>Policy ARN<input autoFocus required value={arn} onChange={e => setArn(e.target.value)} placeholder="arn:aws:iam::aws:policy/AmazonS3ReadOnlyAccess" /></label></Dialog>}
      {dialog === 'delete' && <Dialog danger title={`Delete ${name}?`} action={`Delete ${kind.toLowerCase()}`} onClose={() => setDialog('')} onSubmit={async () => { await api.deleteIdentity(i); reload() }}><p>This cannot be undone.</p></Dialog>}
    </section>
  )
}
