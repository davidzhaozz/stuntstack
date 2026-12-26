import { useCallback, useState } from 'react'
import * as api from './api'
import { Arn, Browse, Code, Copy, Dialog, message, open, usePoll, when } from './ui'

const sample = `Resources:
  Jobs:
    Type: AWS::SQS::Queue
Outputs:
  QueueUrl:
    Value: !Ref Jobs
`
const words = (s: string) => s.toLowerCase().replaceAll('_', ' ')
const tone = (s: string) => (/FAILED|ROLLBACK/.test(s) ? 'error' : s.endsWith('IN_PROGRESS') ? 'hint' : 'good')
const web = (s: string) => /^https?:\/\//.test(s)

export const Cfn = ({ name }: { name: string }) => (
  <Browse title="Stacks" path="cloudformation" chosen={name} list={api.listStacks} idOf={s => s.StackName} label={s => s.StackName} note={s => words(s.StackStatus)}
    create="Create stack" onCreate={(close, reload) => <Create onClose={close} onDone={n => { reload(); open('cloudformation', n) }} />} empty="No stacks yet. A stack is a group of resources made from one template. CDK and SAM make stacks too.">
    {(s, reload) => <View s={s} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [text, setText] = useState(sample)
  return (
    <Dialog title="Create stack" action="Create stack" onClose={onClose} onSubmit={async () => { await api.createStack(name, text); onDone(name) }}>
      <label>Name<input autoFocus required pattern="[A-Za-z][A-Za-z0-9\-]{0,127}" title="Letters, numbers and hyphens. The first must be a letter" value={name} onChange={e => setName(e.target.value)} placeholder="shop" /></label>
      <label>Template, in YAML or JSON<textarea required rows={14} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>
    </Dialog>
  )
}

function View({ s, reload }: { s: api.Stack; reload: () => void }) {
  const [d, setD] = useState<api.StackDetail | null>(null)
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  // Load again when the stack changes, not only at the next poll.
  const load = useCallback(() => { api.stackDetail(s.StackName).then(v => { setD(v); setError('') }, e => setError(message(e))) }, [s.StackName, s.StackStatus])
  usePoll(load)
  return (
    <section className="agent" aria-label={s.StackName}>
      <header>
        <div><h2>{s.StackName}</h2><Arn text={s.StackId} /></div>
        <button className="remove" onClick={() => setDeleting(true)}>Delete</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      <p><span className={tone(s.StackStatus)}>{words(s.StackStatus)}</span>{s.StackStatusReason && `: ${s.StackStatusReason}`}</p>
      {s.Description && <p className="hint">{s.Description}</p>}
      {!!d?.outputs.length && <><h3>Outputs</h3><div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Value</th><th /></tr></thead>
        <tbody>{d.outputs.map(o => <tr key={o.OutputKey}><td>{o.OutputKey}</td><td>{web(o.OutputValue) ? <a href={o.OutputValue} target="_blank" rel="noreferrer">{o.OutputValue}</a> : o.OutputValue}</td><td><Copy text={o.OutputValue} /></td></tr>)}</tbody></table></div></>}
      {!!d?.parameters.length && <><h3>Parameters</h3><div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Value</th></tr></thead>
        <tbody>{d.parameters.map(p => <tr key={p.ParameterKey}><td>{p.ParameterKey}</td><td>{p.ResolvedValue ?? p.ParameterValue}</td></tr>)}</tbody></table></div></>}
      <h3>Resources</h3>
      {d?.resources.length === 0 && <p className="hint">None.</p>}
      {!!d?.resources.length && <div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Type</th><th>Status</th><th>ID</th></tr></thead>
        <tbody>{d.resources.map(r => <tr key={r.LogicalResourceId}><td>{r.LogicalResourceId}</td><td>{r.ResourceType}</td><td className={tone(r.ResourceStatus)}>{words(r.ResourceStatus)}</td><td>{r.PhysicalResourceId}</td></tr>)}</tbody></table></div>}
      <h3>Events</h3>
      {d && <div className="scrollx"><table className="plain"><thead><tr><th>Time</th><th>Name</th><th>Status</th><th>Reason</th></tr></thead>
        <tbody>{d.events.map(e => <tr key={e.EventId}><td>{when(e.Timestamp)}</td><td>{e.LogicalResourceId}</td><td className={tone(e.ResourceStatus)}>{words(e.ResourceStatus)}</td><td>{e.ResourceStatusReason}</td></tr>)}</tbody></table></div>}
      {d && <details><summary>Template</summary><Code text={d.template} aria-label="Template" /></details>}
      {deleting && <Dialog danger title={`Delete ${s.StackName}?`} action="Delete stack" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteStack(s.StackName); setDeleting(false); reload() }}><p>This also deletes its resources, except those the template says to keep.</p></Dialog>}
    </section>
  )
}
