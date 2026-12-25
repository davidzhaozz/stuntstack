import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Dialog, Link, go, message, when } from './ui'

const redriveOf = (q: api.Queue): { deadLetterTargetArn: string; maxReceiveCount: string | number } | null =>
  q.attributes.RedrivePolicy ? JSON.parse(q.attributes.RedrivePolicy) : null

export function Sqs({ name }: { name: string }) {
  const [queues, setQueues] = useState<api.Queue[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const load = useCallback(() => api.listQueues().then(q => { setQueues(q); setError('') }, e => setError(message(e))), [])
  useEffect(() => { load(); const t = setInterval(load, 2000); return () => clearInterval(t) }, [load])
  const queue = queues?.find(q => q.name === name)
  return (
    <div className="split">
      <section className="buckets" aria-label="Queues">
        <header><h1>Queues</h1><button className="primary" onClick={() => setCreating(true)}>Create queue</button></header>
        {error && <p className="error" role="alert">{error}</p>}
        {queues?.length === 0 && <p className="hint">No queues yet. Create one here or from your code.</p>}
        <ul>{queues?.map(q => (
          <li key={q.url}><Link to={`sqs/${q.name}`} aria-current={q.name === name ? 'page' : undefined}>
            <strong>{q.name}</strong><span>{q.attributes.ApproximateNumberOfMessages} ready, {q.attributes.ApproximateNumberOfMessagesNotVisible} in flight</span>
          </Link></li>
        ))}</ul>
      </section>
      {queue ? <Detail key={queue.url} queue={queue} queues={queues!} onChange={load} />
        : <section className="blank"><p>{name && queues ? 'This queue does not exist.' : 'Choose a queue to see its messages.'}</p></section>}
      {creating && <Settings queues={queues ?? []} onClose={() => setCreating(false)} onSave={async (n, a) => { await api.createQueue(n, a); await load(); go(`sqs/${n}`) }} />}
    </div>
  )
}

function Settings({ queue, queues, onClose, onSave }: { queue?: api.Queue; queues: api.Queue[]; onClose: () => void; onSave: (name: string, attributes: Record<string, string>) => Promise<unknown> }) {
  const old = queue && redriveOf(queue)
  const [name, setName] = useState('')
  const [fifo, setFifo] = useState(queue?.name.endsWith('.fifo') ?? false)
  const [content, setContent] = useState(queue ? queue.attributes.ContentBasedDeduplication === 'true' : true)
  const [visibility, setVisibility] = useState(queue?.attributes.VisibilityTimeout ?? '30')
  const [delay, setDelay] = useState(queue?.attributes.DelaySeconds ?? '0')
  const [dlq, setDlq] = useState(old?.deadLetterTargetArn ?? '')
  const [tries, setTries] = useState(String(old?.maxReceiveCount ?? 3))
  const title = queue ? 'Change queue settings' : 'Create queue'
  const save = () => {
    const a: Record<string, string> = { VisibilityTimeout: visibility, DelaySeconds: delay, RedrivePolicy: dlq && JSON.stringify({ deadLetterTargetArn: dlq, maxReceiveCount: +tries }) }
    if (fifo) a.ContentBasedDeduplication = String(content)
    if (fifo && !queue) a.FifoQueue = 'true'
    return onSave(fifo && !name.endsWith('.fifo') ? `${name}.fifo` : name, a)
  }
  return (
    <Dialog title={title} action={queue ? 'Save changes' : title} onClose={onClose} onSubmit={save}>
      {!queue && <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} /></label>}
      {!queue && <label className="check"><input type="checkbox" checked={fifo} onChange={e => { setFifo(e.target.checked); setDlq('') }} />Keep messages in order (FIFO)</label>}
      {fifo && <label className="check"><input type="checkbox" checked={content} onChange={e => setContent(e.target.checked)} />Treat messages with the same body as duplicates</label>}
      <label>Seconds a received message stays hidden<input type="number" min={0} max={43200} required value={visibility} onChange={e => setVisibility(e.target.value)} /></label>
      <label>Seconds to delay new messages<input type="number" min={0} max={900} required value={delay} onChange={e => setDelay(e.target.value)} /></label>
      <label>Dead-letter queue
        <select value={dlq} onChange={e => setDlq(e.target.value)}>
          <option value="">None</option>
          {queues.filter(q => q.name.endsWith('.fifo') === fifo && q.url !== queue?.url).map(q => <option key={q.url} value={q.attributes.QueueArn}>{q.name}</option>)}
        </select>
      </label>
      {dlq && <label>Move a message there after this many tries<input type="number" min={1} max={1000} required value={tries} onChange={e => setTries(e.target.value)} /></label>}
    </Dialog>
  )
}

function Detail({ queue, queues, onChange }: { queue: api.Queue; queues: api.Queue[]; onChange: () => void }) {
  const a = queue.attributes, arn = a.QueueArn, fifo = queue.name.endsWith('.fifo')
  const [messages, setMessages] = useState<api.Peeked[]>([])
  const [body, setBody] = useState('')
  const [group, setGroup] = useState('')
  const [dedup, setDedup] = useState('')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'edit' | 'purge' | 'delete'>('')
  const load = useCallback(() => api.peekQueue(arn).then(setMessages, e => setError(message(e))), [arn])
  useEffect(() => { load(); const t = setInterval(load, 2000); return () => clearInterval(t) }, [load])
  const refresh = () => { load(); onChange() }
  const redrive = redriveOf(queue)
  const isDlq = queues.some(q => redriveOf(q)?.deadLetterTargetArn === arn)

  async function send(e: FormEvent) {
    e.preventDefault()
    setError('')
    try { await api.sendMessage(queue.url, body, group, dedup); setBody(''); setDedup(''); refresh() } catch (e) { setError(message(e)) }
  }
  return (
    <section className="agent" aria-label={queue.name}>
      <header>
        <div><h2>{queue.name}</h2><p className="hint key">{queue.url}</p></div>
        <button onClick={() => setDialog('edit')}>Change settings</button>
        <button onClick={() => setDialog('purge')}>Delete all messages</button>
        <button onClick={() => setDialog('delete')}>Delete queue</button>
      </header>
      <p>Received messages stay hidden for {a.VisibilityTimeout} seconds.{redrive && ` After ${redrive.maxReceiveCount} tries they move to ${redrive.deadLetterTargetArn.split(':').pop()}.`}</p>
      <form onSubmit={send}>
        <label>Message<textarea rows={3} required value={body} onChange={e => setBody(e.target.value)} spellCheck={false} /></label>
        {fifo && <label>Group<input required value={group} onChange={e => setGroup(e.target.value)} placeholder="Messages in one group stay in order" /></label>}
        {fifo && <label>Deduplication ID<input value={dedup} required={a.ContentBasedDeduplication !== 'true'} onChange={e => setDedup(e.target.value)} /></label>}
        <div className="inline"><button className="primary">Send message</button></div>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      <div className="inline"><h3>Messages</h3>{isDlq && messages.length > 0 && <button onClick={() => api.redriveQueue(arn).then(refresh, e => setError(message(e)))}>Return messages to their queue</button>}</div>
      {messages.length === 0 ? <p className="hint">The queue is empty.</p> : <>
        <p className="hint">Looking here does not receive messages or change them. {messages.length === 100 && 'The first 100 are shown.'}</p>
        <div className="scrollx"><table className="plain">
          <thead><tr><th>Body</th><th>State</th><th className="num">Tries</th>{fifo && <th>Group</th>}<th>Sent</th></tr></thead>
          <tbody>{messages.map(m => (
            <tr key={m.id}><td><pre className="cell">{m.body}</pre>{Object.entries(m.attributes).map(([k, v]) => <p className="hint" key={k}>{k}: {v.StringValue ?? 'binary data'}</p>)}</td>
              <td>{m.state}</td><td className="num">{m.receives}</td>{fifo && <td>{m.group}</td>}<td>{when(m.sent)}</td></tr>
          ))}</tbody>
        </table></div>
      </>}
      {dialog === 'edit' && <Settings queue={queue} queues={queues} onClose={() => setDialog('')} onSave={async (_, a) => { await api.updateQueue(queue.url, a); onChange() }} />}
      {dialog === 'purge' && <Dialog danger title={`Delete all messages in ${queue.name}?`} action="Delete all messages" onClose={() => setDialog('')} onSubmit={async () => { await api.purgeQueue(queue.url); refresh() }}>
        <p>Messages being worked on are deleted too. This cannot be undone.</p>
      </Dialog>}
      {dialog === 'delete' && <Dialog danger title={`Delete ${queue.name}?`} action="Delete queue" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteQueue(queue.url); onChange(); go('sqs') }}>
        <p>Its messages are deleted too. This cannot be undone.</p>
      </Dialog>}
    </section>
  )
}
