import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Arn, Browse, Code, Deliveries, Dialog, go, lastPart, message, usePoll, when } from './ui'

export const Events = ({ name }: { name: string }) => (
  <Browse title="Event buses" path="events" chosen={name} list={api.listBuses} idOf={b => b.Name} label={b => b.Name}
    create="Create bus" onCreate={(close, reload) => <CreateBus onClose={close} onDone={n => { reload(); go(`events/${n}`) }} />} empty="">
    {(b, reload) => <Bus bus={b} onChange={reload} />}
  </Browse>
)

function CreateBus({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  return <Dialog title="Create bus" action="Create bus" onClose={onClose} onSubmit={async () => { await api.createBus(name); onDone(name) }}>
    <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} /></label>
  </Dialog>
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
        <div><h2>{bus.Name}</h2><Arn text={bus.Arn} /></div>
        {bus.Name !== 'default' && <button className="remove" onClick={() => setDialog('delete')}>Delete bus</button>}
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
          <tr key={e.id}><td><details><summary>{e.event['detail-type']} from {e.event.source}</summary><Code text={JSON.stringify(e.event)} /></details></td><td><Deliveries list={e.deliveries} /></td><td>{when(e.at)}</td></tr>
        ))}</tbody></table></div>
      )}
      {dialog === 'rule' && <CreateRule bus={bus.Name} onClose={() => setDialog('')} onDone={load} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${bus.Name}?`} action="Delete bus" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteBus(bus.Name); onChange() }}><p>Delete its rules first.</p></Dialog>}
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
