import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Deliveries, Dialog, Link, go, lastPart, message, usePoll, when } from './ui'

export function Events({ name }: { name: string }) {
  const [buses, setBuses] = useState<{ Name: string; Arn: string }[]>([])
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const [newName, setNewName] = useState('')
  const load = useCallback(() => { api.listBuses().then(b => { setBuses(b); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  const bus = buses.find(b => b.Name === (name || 'default'))
  return (
    <div className="split">
      <section className="buckets" aria-label="Event buses">
        <header><h1>Event buses</h1><button className="primary" onClick={() => setCreating(true)}>Create bus</button></header>
        {error && <p className="error" role="alert">{error}</p>}
        <ul>{buses.map(b => <li key={b.Arn}><Link to={`events/${b.Name}`} aria-current={b === bus ? 'page' : undefined}><strong>{b.Name}</strong></Link></li>)}</ul>
      </section>
      {bus ? <Bus key={bus.Arn} bus={bus} onChange={load} /> : <section className="blank"><p>{buses.length > 0 && 'This event bus does not exist.'}</p></section>}
      {creating && <Dialog title="Create bus" action="Create bus" onClose={() => setCreating(false)} onSubmit={async () => { await api.createBus(newName); load(); go(`events/${newName}`) }}>
        <label>Name<input autoFocus required value={newName} onChange={e => setNewName(e.target.value)} /></label>
      </Dialog>}
    </div>
  )
}

function Bus({ bus, onChange }: { bus: { Name: string; Arn: string }; onChange: () => void }) {
  const [rules, setRules] = useState<api.Rule[]>([])
  const [recent, setRecent] = useState<api.SentEvent[]>([])
  const [source, setSource] = useState('my.app')
  const [type, setType] = useState('Order placed')
  const [detail, setDetail] = useState('{"orderId": 1}')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'rule' | 'delete' | api.Rule>('')
  const load = useCallback(() => {
    Promise.all([api.listRules(bus.Name), api.recentEvents()]).then(([r, e]) => { setRules(r); setRecent(e.filter(e => e.bus === bus.Arn || (bus.Name === 'default' && e.bus.includes(':rule/')))) }, e => setError(message(e)))
  }, [bus.Name, bus.Arn])
  usePoll(load)
  async function send(e: FormEvent) {
    e.preventDefault()
    setError('')
    try { await api.putEvent(bus.Name, source, type, detail); load() } catch (e) { setError(message(e)) }
  }
  return (
    <section className="agent" aria-label={bus.Name}>
      <header>
        <div><h2>{bus.Name}</h2><p className="hint key">{bus.Arn}</p></div>
        {bus.Name !== 'default' && <button onClick={() => setDialog('delete')}>Delete bus</button>}
      </header>
      <div className="inline"><h3>Rules</h3><button onClick={() => setDialog('rule')}>Create rule</button></div>
      {rules.length === 0 ? <p className="hint">No rules yet, so events on this bus go nowhere.</p> : (
        <div className="scrollx"><table className="plain"><thead><tr><th>Rule</th><th>Runs on</th><th>Sends to</th><th /></tr></thead><tbody>{rules.map(r => (
          <tr key={r.Name}><td>{r.Name}{r.State === 'DISABLED' && <p className="hint">Off</p>}</td><td><pre className="cell">{r.ScheduleExpression ?? r.EventPattern}</pre></td>
            <td>{r.targets.map(t => <p key={t.Id}>{t.Arn.split(':')[2]} {lastPart(t.Arn)}</p>)}{!r.targets.length && <span className="hint">Nothing</span>}</td>
            <td><span className="inline"><button className="small" onClick={() => api.setRule(bus.Name, r.Name, r.State === 'DISABLED').then(load, e => setError(message(e)))}>{r.State === 'DISABLED' ? 'Turn on' : 'Turn off'}</button>
              <button className="small" onClick={() => setDialog(r)}>Delete rule</button></span></td></tr>
        ))}</tbody></table></div>
      )}
      <form onSubmit={send}>
        <div className="pair"><label>Source<input required value={source} onChange={e => setSource(e.target.value)} /></label><label>Type<input required value={type} onChange={e => setType(e.target.value)} /></label></div>
        <label>Detail<textarea rows={3} required value={detail} onChange={e => setDetail(e.target.value)} spellCheck={false} /></label>
        <div className="inline"><button className="primary">Send event</button></div>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      <h3>Recent events</h3>
      {recent.length === 0 ? <p className="hint">Events sent since the emulator started show up here.</p> : (
        <div className="scrollx"><table className="plain"><thead><tr><th>Event</th><th>Delivered to</th><th>Time</th></tr></thead><tbody>{recent.map(e => (
          <tr key={e.id}><td><details><summary>{e.event['detail-type']} from {e.event.source}</summary><pre>{JSON.stringify(e.event, null, 2)}</pre></details></td><td><Deliveries list={e.deliveries} /></td><td>{when(e.at)}</td></tr>
        ))}</tbody></table></div>
      )}
      {dialog === 'rule' && <CreateRule bus={bus.Name} onClose={() => setDialog('')} onDone={load} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${bus.Name}?`} action="Delete bus" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteBus(bus.Name); onChange(); go('events') }}><p>Delete its rules first.</p></Dialog>}
      {typeof dialog === 'object' && <Dialog danger title={`Delete ${dialog.Name}?`} action="Delete rule" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteRule(bus.Name, dialog); load() }}><p>Events that match it will no longer be sent on.</p></Dialog>}
    </section>
  )
}

function CreateRule({ bus, onClose, onDone }: { bus: string; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState('')
  const [timed, setTimed] = useState(false)
  const [pattern, setPattern] = useState('{"source": ["my.app"]}')
  const [schedule, setSchedule] = useState('rate(1 minute)')
  const [target, setTarget] = useState('')
  const [targets, setTargets] = useState<string[]>([])
  useEffect(() => { Promise.all([api.listQueues(), api.listTopics(), api.listBuses()]).then(([q, t, b]) => setTargets([...q.map(q => q.attributes.QueueArn), ...t.filter(t => !t.endsWith('.fifo')), ...b.filter(b => b.Name !== bus).map(b => b.Arn)]), () => {}) }, [bus])
  return (
    <Dialog title="Create rule" action="Create rule" onClose={onClose} onSubmit={async () => { await api.createRule(bus, name, timed ? '' : pattern, timed ? schedule : '', target); onDone() }}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} /></label>
      {bus === 'default' && <label>Runs on<select value={timed ? 'time' : 'event'} onChange={e => setTimed(e.target.value === 'time')}><option value="event">Events that match a pattern</option><option value="time">A schedule</option></select></label>}
      {timed ? <label>Schedule, in UTC<input required value={schedule} onChange={e => setSchedule(e.target.value)} /></label>
        : <label>Pattern<textarea rows={5} required value={pattern} onChange={e => setPattern(e.target.value)} spellCheck={false} /></label>}
      <label>Send to<select required value={target} onChange={e => setTarget(e.target.value)}><option value="">Choose a queue, topic or bus</option>{targets.map(t => <option key={t} value={t}>{t.split(':')[2]} {lastPart(t)}</option>)}</select></label>
    </Dialog>
  )
}
