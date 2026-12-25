import { useCallback, useState, type FormEvent } from 'react'
import * as api from './api'
import { Deliveries, Dialog, Link, go, lastPart, message, usePoll, when } from './ui'

const kinds: Record<string, string> = { sqs: 'Queue', http: 'Web address (http)', https: 'Web address (https)', email: 'Email, shown here only', sms: 'Text message, shown here only' }

export function Sns({ name }: { name: string }) {
  const [topics, setTopics] = useState<string[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const load = useCallback(() => { api.listTopics().then(t => { setTopics(t); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  const arn = topics?.find(t => lastPart(t) === name)
  return (
    <div className="split">
      <section className="buckets" aria-label="Topics">
        <header><h1>Topics</h1><button className="primary" onClick={() => setCreating(true)}>Create topic</button></header>
        {error && <p className="error" role="alert">{error}</p>}
        {topics?.length === 0 && <p className="hint">No topics yet. Create one here or from your code.</p>}
        <ul>{topics?.map(t => <li key={t}><Link to={`sns/${lastPart(t)}`} aria-current={t === arn ? 'page' : undefined}><strong>{lastPart(t)}</strong></Link></li>)}</ul>
      </section>
      {arn ? <Topic key={arn} arn={arn} onChange={load} /> : <section className="blank"><p>{name && topics ? 'This topic does not exist.' : 'Choose a topic to see who gets its messages.'}</p></section>}
      {creating && <Create onClose={() => setCreating(false)} onDone={n => { load(); go(`sns/${n}`) }} />}
    </div>
  )
}

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [fifo, setFifo] = useState(false)
  const full = fifo && !name.endsWith('.fifo') ? `${name}.fifo` : name
  return (
    <Dialog title="Create topic" action="Create topic" onClose={onClose} onSubmit={async () => { await api.createTopic(full, fifo); onDone(full) }}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} /></label>
      <label className="check"><input type="checkbox" checked={fifo} onChange={e => setFifo(e.target.checked)} />Keep messages in order (FIFO)</label>
    </Dialog>
  )
}

function Topic({ arn, onChange }: { arn: string; onChange: () => void }) {
  const fifo = arn.endsWith('.fifo')
  const [subs, setSubs] = useState<api.Subscription[]>([])
  const [recent, setRecent] = useState<api.Published[]>([])
  const [text, setText] = useState('')
  const [subject, setSubject] = useState('')
  const [group, setGroup] = useState('')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'subscribe' | 'delete'>('')
  const load = useCallback(() => {
    Promise.all([api.listSubscriptions(arn), api.recentMessages()]).then(([s, r]) => { setSubs(s); setRecent(r.filter(m => m.topic === arn)) }, e => setError(message(e)))
  }, [arn])
  usePoll(load)
  async function send(e: FormEvent) {
    e.preventDefault()
    setError('')
    try { await api.publish(arn, text, subject, group); setText(''); load() } catch (e) { setError(message(e)) }
  }
  return (
    <section className="agent" aria-label={lastPart(arn)}>
      <header>
        <div><h2>{lastPart(arn)}</h2><p className="hint key">{arn}</p></div>
        <button onClick={() => setDialog('delete')}>Delete topic</button>
      </header>
      <div className="inline"><h3>Subscriptions</h3><button onClick={() => setDialog('subscribe')}>Add subscription</button></div>
      {subs.length === 0 ? <p className="hint">Nobody gets these messages yet.</p> : (
        <div className="scrollx"><table className="plain"><thead><tr><th>Sent to</th><th>State</th><th /></tr></thead><tbody>{subs.map(s => {
          const pending = s.SubscriptionArn === 'PendingConfirmation'
          return <tr key={s.Protocol + s.Endpoint}><td className="key">{s.Endpoint}</td><td>{pending ? 'Waiting for the address to confirm' : 'Active'}</td>
            <td>{!pending && <button className="small" onClick={() => api.unsubscribe(s.SubscriptionArn).then(load, e => setError(message(e)))}>Remove</button>}</td></tr>
        })}</tbody></table></div>
      )}
      <form onSubmit={send}>
        <label>Message<textarea rows={3} required value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>
        <label>Subject, optional<input maxLength={100} value={subject} onChange={e => setSubject(e.target.value)} /></label>
        {fifo && <label>Group<input required value={group} onChange={e => setGroup(e.target.value)} placeholder="Messages in one group stay in order" /></label>}
        <div className="inline"><button className="primary">Publish message</button></div>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      <h3>Recent messages</h3>
      {recent.length === 0 ? <p className="hint">Messages published since the emulator started show up here.</p> : (
        <div className="scrollx"><table className="plain"><thead><tr><th>Message</th><th>Delivered to</th><th>Time</th></tr></thead><tbody>{recent.map(m => (
          <tr key={m.id}><td>{m.subject && <strong>{m.subject}</strong>}<pre className="cell">{m.message}</pre></td><td><Deliveries list={m.deliveries} /></td><td>{when(m.at)}</td></tr>
        ))}</tbody></table></div>
      )}
      {dialog === 'subscribe' && <Subscribe arn={arn} fifo={fifo} onClose={() => setDialog('')} onDone={load} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${lastPart(arn)}?`} action="Delete topic" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteTopic(arn); onChange(); go('sns') }}>
        <p>Its subscriptions are deleted too.</p>
      </Dialog>}
    </section>
  )
}

function Subscribe({ arn, fifo, onClose, onDone }: { arn: string; fifo: boolean; onClose: () => void; onDone: () => void }) {
  const [kind, setKind] = useState('sqs')
  const [to, setTo] = useState('')
  const [raw, setRaw] = useState(false)
  const [filter, setFilter] = useState('')
  const [queues, setQueues] = useState<api.Queue[]>([])
  usePoll(useCallback(() => { api.listQueues().then(setQueues, () => {}) }, []))
  return (
    <Dialog title="Add subscription" action="Add subscription" onClose={onClose} onSubmit={async () => { await api.subscribe(arn, kind, to, raw, filter); onDone() }}>
      {!fifo && <label>Send to<select value={kind} onChange={e => { setKind(e.target.value); setTo('') }}>{Object.entries(kinds).map(([k, v]) => <option key={k} value={k}>{v}</option>)}</select></label>}
      {kind === 'sqs'
        ? <label>Queue<select required value={to} onChange={e => setTo(e.target.value)}><option value="">Choose a queue</option>{queues.filter(q => fifo || !q.name.endsWith('.fifo')).map(q => <option key={q.url} value={q.attributes.QueueArn}>{q.name}</option>)}</select></label>
        : <label>Address<input required value={to} onChange={e => setTo(e.target.value)} placeholder={kind.startsWith('http') ? `${kind}://localhost:3000/hook` : ''} /></label>}
      {(kind === 'sqs' || kind.startsWith('http')) && <label className="check"><input type="checkbox" checked={raw} onChange={e => setRaw(e.target.checked)} />Send only the message, without SNS details around it</label>}
      <label>Filter, optional<textarea rows={3} value={filter} onChange={e => setFilter(e.target.value)} placeholder={'{"kind": ["order"]}'} spellCheck={false} /></label>
    </Dialog>
  )
}
