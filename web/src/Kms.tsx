import { useState } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, day, message, open } from './ui'

const purposes: Record<string, [string, string]> = { ENCRYPT_DECRYPT: ['Encrypt and decrypt', 'SYMMETRIC_DEFAULT'], SIGN_VERIFY: ['Sign and verify', 'ECC_NIST_P256'], GENERATE_VERIFY_MAC: ['Message authentication codes', 'HMAC_256'] }
const states: Record<string, string> = { Enabled: 'Ready', Disabled: 'Turned off', PendingDeletion: 'Waiting to be deleted' }
const specs: Record<string, string[]> = { ENCRYPT_DECRYPT: ['SYMMETRIC_DEFAULT', 'RSA_2048', 'RSA_3072', 'RSA_4096'], SIGN_VERIFY: ['ECC_NIST_P256', 'ECC_NIST_P384', 'ECC_NIST_P521', 'ECC_SECG_P256K1', 'RSA_2048', 'RSA_3072', 'RSA_4096'], GENERATE_VERIFY_MAC: ['HMAC_224', 'HMAC_256', 'HMAC_384', 'HMAC_512'] }
const nameOf = (k: api.Key) => k.aliases[0]?.replace('alias/', '') ?? k.KeyId

export const Kms = ({ id }: { id: string }) => (
  <Browse title="Keys" path="kms" chosen={id} list={api.listKeys} idOf={k => k.KeyId} label={nameOf} note={k => `${purposes[k.KeyUsage][0]}. ${states[k.KeyState]}`}
    create="Create key" onCreate={(close, reload) => <Create onClose={close} onDone={k => { reload(); open('kms', k) }} />} empty="No keys yet. Create one here or from your code." choose="Choose a key to use or change it.">
    {(k, reload) => <KeyView k={k} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (id: string) => void }) {
  const [alias, setAlias] = useState('')
  const [usage, setUsage] = useState('ENCRYPT_DECRYPT')
  const [spec, setSpec] = useState('SYMMETRIC_DEFAULT')
  return (
    <Dialog title="Create key" action="Create key" onClose={onClose} onSubmit={async () => onDone(await api.createKey(alias, spec, usage))}>
      <label>Alias, optional<input autoFocus value={alias} onChange={e => setAlias(e.target.value)} placeholder="my-app" /></label>
      <label>Use it to<select value={usage} onChange={e => { setUsage(e.target.value); setSpec(purposes[e.target.value][1]) }}>{Object.entries(purposes).map(([k, [v]]) => <option key={k} value={k}>{v}</option>)}</select></label>
      <label>Key type<select value={spec} onChange={e => setSpec(e.target.value)}>{specs[usage].map(s => <option key={s}>{s}</option>)}</select></label>
    </Dialog>
  )
}

function KeyView({ k, reload }: { k: api.Key; reload: () => void }) {
  const [plain, setPlain] = useState('')
  const [data, setData] = useState('')
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  const attempt = (p: Promise<unknown>) => { setError(''); p.catch(e => setError(message(e) || 'This data was not encrypted here, or it is incomplete.')) }
  const change = (op: Parameters<typeof api.changeKey>[0]) => attempt(api.changeKey(op, k.KeyId).then(reload))
  return (
    <section className="agent" aria-label={nameOf(k)}>
      <header>
        <div><h2>{nameOf(k)}</h2><p className="hint key">{k.Arn}</p></div>
        {k.KeyManager === 'CUSTOMER' && (k.KeyState === 'PendingDeletion' ? <button onClick={() => change('CancelKeyDeletion')}>Keep this key</button> : <>
          <button onClick={() => change(k.KeyState === 'Enabled' ? 'DisableKey' : 'EnableKey')}>{k.KeyState === 'Enabled' ? 'Turn off' : 'Turn on'}</button>
          <button onClick={() => setDeleting(true)}>Delete key</button></>)}
      </header>
      <p>{purposes[k.KeyUsage][0]}, {k.KeySpec}. {k.KeyState === 'PendingDeletion' ? `It will be deleted ${day(k.DeletionDate!)}.` : `${states[k.KeyState]}.`}{k.KeyManager === 'AWS' && ' Other services here use it when you do not choose a key.'}</p>
      {k.Description && <p className="hint">{k.Description}</p>}
      {k.KeySpec === 'SYMMETRIC_DEFAULT' && k.KeyState === 'Enabled' && <>
        <h3>Try it</h3>
        <label>Text<textarea rows={3} value={plain} onChange={e => setPlain(e.target.value)} spellCheck={false} /></label>
        <div className="inline"><button disabled={!plain} onClick={() => attempt(api.encrypt(k.KeyId, plain).then(setData))}>Encrypt text</button><button disabled={!data} onClick={() => attempt(api.decrypt(data).then(setPlain))}>Decrypt data</button></div>
        <label>Encrypted data, in base64<textarea rows={4} value={data} onChange={e => setData(e.target.value)} spellCheck={false} /></label>
        {data && <div><Copy text={data} /></div>}
      </>}
      {error && <p className="error" role="alert">{error}</p>}
      {deleting && <Dialog danger title={`Delete ${nameOf(k)}?`} action="Delete key" onClose={() => setDeleting(false)} onSubmit={async () => { await api.changeKey('ScheduleKeyDeletion', k.KeyId); reload() }}><p>It stops working now and is gone in 30 days. After that, nothing it encrypted can be read.</p></Dialog>}
    </section>
  )
}
