import { useCallback, useMemo, useState } from 'react'
import * as api from './api'
import { draw, type Flow } from './flow'
import { Browse, Copy, Dialog, day, lastPart, message, open, usePoll } from './ui'

const sample = JSON.stringify({
  StartAt: 'Check order',
  States: {
    'Check order': { Type: 'Choice', Choices: [{ Variable: '$.amount', NumericGreaterThan: 100, Next: 'Ask a person' }], Default: 'Approve' },
    'Ask a person': { Type: 'Wait', Seconds: 3, Next: 'Approve' },
    Approve: { Type: 'Pass', Parameters: { 'order.$': '$', approved: true }, End: true },
  },
}, null, 2)
const words: Record<string, string> = { RUNNING: 'running', SUCCEEDED: 'succeeded', FAILED: 'failed', TIMED_OUT: 'timed out', ABORTED: 'stopped', CAUGHT: 'failed, then caught' }
const tone = (s: string) => (s === 'SUCCEEDED' ? 'good' : s === 'RUNNING' ? '' : s === 'CAUGHT' ? 'hint' : 'error')
const took = (from: number, to?: number) => { const s = (to ?? Date.now() / 1000) - from; return s >= 60 ? `${Math.floor(s / 60)} min ${Math.round(s % 60)} s` : s >= 1 ? `${s.toFixed(1)} s` : `${Math.max(0, Math.round(s * 1000))} ms` }
const pretty = (s?: string) => { try { return JSON.stringify(JSON.parse(s ?? ''), null, 2) } catch { return s ?? '' } }

export const Sfn = ({ name }: { name: string }) => (
  <Browse title="State machines" path="states" chosen={name} list={api.listMachines} idOf={m => m.name} label={m => m.name} note={m => (m.type === 'EXPRESS' ? 'Express' : 'Standard')}
    create="Create" onCreate={(close, reload) => <Edit onClose={close} onDone={n => { reload(); open('states', n) }} />} empty="No state machines yet. A state machine is a workflow: steps that call functions and services in order." choose="Choose a state machine to see its steps and run it.">
    {(m, reload) => <View m={m} reload={reload} />}
  </Browse>
)

function Edit({ m, onClose, onDone }: { m?: api.Machine; onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [type, setType] = useState('STANDARD')
  const [text, setText] = useState(m ? pretty(m.definition) : sample)
  return (
    <Dialog title={m ? `Change ${m.name}` : 'Create state machine'} action={m ? 'Save' : 'Create state machine'} onClose={onClose} onSubmit={async () => { await (m ? api.updateMachine(m.stateMachineArn, text) : api.createMachine(name, type, text)); onDone(m?.name ?? name) }}>
      {!m && <label>Name<input autoFocus required pattern="[A-Za-z0-9_\-]{1,80}" title="Letters, numbers, hyphens and underscores" value={name} onChange={e => setName(e.target.value)} placeholder="orders" /></label>}
      {!m && <label>Type<select value={type} onChange={e => setType(e.target.value)}><option value="STANDARD">Standard: can run for a long time</option><option value="EXPRESS">Express: short, up to 5 minutes</option></select></label>}
      <label>Definition, in Amazon States Language<textarea required rows={14} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>
    </Dialog>
  )
}

function View({ m, reload }: { m: api.Machine; reload: () => void }) {
  const [full, setFull] = useState<api.Machine | null>(null)
  const [runs, setRuns] = useState<api.Execution[] | null>(null)
  const [picked, setPicked] = useState('')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'start' | 'edit' | 'delete' | null>(null)
  const [input, setInput] = useState('{}')
  const load = useCallback(() => {
    Promise.all([api.getMachine(m.stateMachineArn), api.listExecutions(m.stateMachineArn)]).then(([f, r]) => { setFull(f); setRuns(r); setError('') }, e => setError(message(e)))
  }, [m.stateMachineArn])
  usePoll(load)
  return (
    <section className="agent" aria-label={m.name}>
      <header>
        <div><h2>{m.name}</h2><p className="hint key">{m.stateMachineArn}</p></div>
        <button className="primary" onClick={() => setDialog('start')}>Start execution</button>
        <button onClick={() => setDialog('edit')} disabled={!full}>Change</button>
        <button onClick={() => setDialog('delete')}>Delete</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      {picked ? <Run key={picked} arn={picked} pick={setPicked} /> : full?.definition && <Graph definition={full.definition} />}
      <h3>Executions</h3>
      {runs?.length === 0 && <p className="hint">None yet. Start one here, or from your code.</p>}
      {!!runs?.length && <div className="scrollx"><table className="plain"><thead><tr><th>Name</th><th>Status</th><th>Started</th><th>Took</th></tr></thead>
        <tbody>{runs.map(r => <tr key={r.executionArn} className={r.executionArn === picked ? 'selected' : undefined}>
          <td><button className="crumb" aria-expanded={r.executionArn === picked} onClick={() => setPicked(r.executionArn === picked ? '' : r.executionArn)}>{r.name}</button></td>
          <td className={tone(r.status)}>{words[r.status]}{r.error && `: ${r.error}`}</td><td>{day(r.startDate)}</td><td>{took(r.startDate, r.stopDate)}</td></tr>)}</tbody></table></div>}
      {dialog === 'start' && <Dialog title={`Start ${m.name}`} action="Start execution" onClose={() => setDialog(null)} onSubmit={async () => { setPicked(await api.startExecution(m.stateMachineArn, input)); load() }}>
        <label>Input, in JSON<textarea autoFocus required rows={8} value={input} onChange={e => setInput(e.target.value)} spellCheck={false} /></label></Dialog>}
      {dialog === 'edit' && full && <Edit m={full} onClose={() => setDialog(null)} onDone={load} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${m.name}?`} action="Delete state machine" onClose={() => setDialog(null)} onSubmit={async () => { await api.deleteMachine(m.stateMachineArn); reload() }}><p>Running executions are stopped.</p></Dialog>}
    </section>
  )
}

type Step = { id: number; name: string; type: string; from: number; to?: number; status: string; input?: string; output?: string; variables?: Record<string, string>; events: api.HistoryEvent[] }
const details = (e: api.HistoryEvent) => (Object.entries(e).find(([k]) => k.endsWith('EventDetails'))?.[1] ?? {}) as Record<string, string>

/** Groups the history by state. Each event names the one before it, also within branches. */
function steps(events: api.HistoryEvent[], status: string): Step[] {
  type Frame = { step: Step; outer?: Frame }
  const out: Step[] = [], at = new Map<number, Frame | undefined>()
  for (const e of events) {
    let frame = at.get(e.previousEventId)
    const d = details(e)
    if (e.type.endsWith('StateEntered')) {
      const step: Step = { id: e.id, name: d.name, type: e.type.slice(0, -12), from: e.timestamp, status: 'RUNNING', input: d.input, events: [] }
      out.push(step)
      frame = { step, outer: frame }
    } else if (e.type.endsWith('StateExited')) {
      while (frame && frame.step.name !== d.name) { if (!frame.step.to) Object.assign(frame.step, { to: e.timestamp, status: 'FAILED' }); frame = frame.outer }
      if (frame) {
        const s = frame.step
        const last = [...s.events].reverse().find(x => /(Failed|TimedOut|Succeeded)$/.test(x.type))
        Object.assign(s, { to: e.timestamp, output: d.output, variables: d.assignedVariables, status: last && !last.type.endsWith('Succeeded') ? 'CAUGHT' : 'SUCCEEDED' })
        frame = frame.outer
      }
    } else if (/^(Parallel|Map)State|^MapRun/.test(e.type)) {
      const kind = e.type.startsWith('Parallel') ? 'Parallel' : 'Map'
      let f = frame
      while (f && f.step.type !== kind) f = f.outer
      f?.step.events.push(e)
    } else if (!/^(Execution|MapIteration)/.test(e.type)) frame?.step.events.push(e)
    at.set(e.id, frame)
  }
  if (status !== 'RUNNING') for (const s of out) if (!s.to) Object.assign(s, { status: status === 'SUCCEEDED' ? 'ABORTED' : status, to: events[events.length - 1].timestamp })
  return out
}

function Graph({ definition, done, chosen, pick }: { definition: string; done?: Step[]; chosen?: string; pick?: (name: string) => void }) {
  const d = useMemo(() => { try { return draw(JSON.parse(definition) as Flow) } catch { return null } }, [definition])
  if (!d) return null
  return (
    <div className="flow scrollx">
      <svg width={d.w + 8} height={d.h + 8} viewBox={`-4 -4 ${d.w + 8} ${d.h + 8}`} role="group" aria-label="Steps of the workflow">
        <defs><marker id="tip" viewBox="0 0 8 8" refX="4" refY="4" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M0,0 L8,4 L0,8 z" /></marker></defs>
        {d.boxes.map(b => {
          const mine = done?.filter(s => s.name === b.name) ?? []
          const status = ['FAILED', 'TIMED_OUT', 'ABORTED', 'RUNNING', 'CAUGHT', 'SUCCEEDED'].find(s => mine.some(m => m.status === s)) ?? ''
          const about = `${b.type}${mine.length > 1 ? `, ${mine.length} times` : ''}${status && status !== 'SUCCEEDED' ? `, ${words[status]}` : ''}`
          const cut = b.name.length > 22 && !b.outer ? `${b.name.slice(0, 21)}…` : b.name
          return (
            <g key={b.name} className={`state ${status.toLowerCase()}${b.outer ? ' outer' : ''}${chosen === b.name ? ' chosen' : ''}`} transform={`translate(${b.x},${b.y})`}
              {...(mine.length && pick && { role: 'button', tabIndex: 0, onClick: () => pick(b.name), onKeyDown: e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); pick(b.name) } } })}>
              <title>{`${b.name}: ${about}`}</title>
              <rect width={b.w} height={b.h} rx="4" />
              {b.outer ? <text x="14" y="18">{cut} <tspan>{about}</tspan></text> : <><text x="12" y="20">{cut}</text><text x="12" y="36" className="kind">{about}</text></>}
            </g>
          )
        })}
        {d.lines.map((l, i) => <path key={i} d={l.path} className={`arrow${l.caught ? ' caught' : ''}`} markerEnd="url(#tip)" />)}
      </svg>
    </div>
  )
}

function Run({ arn, pick }: { arn: string; pick: (arn: string) => void }) {
  const [e, setE] = useState<api.ExecutionDetail | null>(null)
  const [error, setError] = useState('')
  const [chosen, setChosen] = useState<number | null>(null)
  const load = useCallback(() => { api.getExecution(arn).then(v => { setE(v); setError('') }, x => setError(message(x))) }, [arn])
  usePoll(load)
  const all = useMemo(() => (e ? steps(e.events, e.status) : []), [e])
  if (!e) return error ? <p className="error" role="alert">{error}</p> : null
  const act = (p: Promise<unknown>) => p.then(load, x => setError(message(x)))
  const step = all.find(s => s.id === chosen) ?? all.find(s => ['FAILED', 'TIMED_OUT'].includes(s.status))
  const express = arn.includes(':express:')
  return (
    <section className="result" aria-label={`Execution ${e.name}`}>
      <div className="inline"><h3>{e.name}</h3><span className={tone(e.status)}>{words[e.status]}</span>
        {e.status === 'RUNNING' && !express && <button onClick={() => act(api.stopExecution(arn))}>Stop</button>}
        {!['RUNNING', 'SUCCEEDED'].includes(e.status) && !express && !e.mapRunArn && <button onClick={() => act(api.redrive(arn))}>Continue from the failed step</button>}
        <button onClick={() => pick('')}>Close</button></div>
      {error && <p className="error" role="alert">{error}</p>}
      {(e.error || e.cause) && <p className="error">{[e.error, e.cause].filter(Boolean).join(': ')}</p>}
      <Graph definition={e.definition} done={all} chosen={step?.name} pick={n => setChosen(all.filter(s => s.name === n).pop()!.id)} />
      <div className="pair">
        <div><strong>Input</strong><pre>{pretty(e.input)}</pre></div>
        {e.output !== undefined && <div><strong>Output</strong><pre>{pretty(e.output)}</pre></div>}
      </div>
      <div className="scrollx"><table className="plain"><thead><tr><th>Step</th><th>Status</th><th>Type</th><th>Took</th></tr></thead>
        <tbody>{all.slice(0, 200).map(s => <tr key={s.id} className={s === step ? 'selected' : undefined}><td><button className="crumb" aria-pressed={s === step} onClick={() => setChosen(s.id)}>{s.name}</button></td><td className={tone(s.status)}>{words[s.status]}</td><td>{s.type}</td><td>{took(s.from, s.to)}</td></tr>)}</tbody></table></div>
      {all.length > 200 && <p className="hint">The first 200 of {all.length} steps are shown.</p>}
      {step && <StepView s={step} pick={pick} />}
      <p className="inline"><code className="key">{arn}</code><Copy text={arn} /></p>
    </section>
  )
}

function StepView({ s, pick }: { s: Step; pick: (arn: string) => void }) {
  const run = s.events.map(e => details(e).mapRunArn).find(Boolean)
  const [children, setChildren] = useState<api.Execution[]>([])
  usePoll(useCallback(() => { if (run) api.listChildren(run).then(setChildren, () => {}) }, [run]))
  return (
    <section className="result" aria-label={`Step ${s.name}`}>
      <h3>{s.name}</h3>
      <div className="pair">
        <div><strong>Input</strong><pre>{pretty(s.input)}</pre></div>
        {s.output !== undefined && <div><strong>Output</strong><pre>{pretty(s.output)}</pre></div>}
        {s.variables && <div><strong>Variables set</strong><pre>{Object.entries(s.variables).map(([k, v]) => `${k} = ${v}`).join('\n')}</pre></div>}
      </div>
      {!!s.events.length && <ul className="events">{s.events.map(e => {
        const d = details(e)
        const text = d.error ? `${d.error}${d.cause ? `: ${d.cause}` : ''}` : d.parameters ?? (e.type.endsWith('Scheduled') ? d.input : d.output)
        return <li key={e.id}><span className="hint">{new Date(e.timestamp * 1000).toLocaleTimeString()}</span> <span className={d.error ? 'error' : undefined}>{e.type.replace(/([a-z])([A-Z])/g, (_, a, b) => `${a} ${b.toLowerCase()}`)}</span>{text && <details><summary>{d.error ?? 'Data'}</summary><pre>{pretty(text)}</pre></details>}</li>
      })}</ul>}
      {!!children.length && <div className="scrollx"><table className="plain"><thead><tr><th>Item's own execution</th><th>Status</th><th>Took</th></tr></thead><tbody>{children.map(c => <tr key={c.executionArn}><td><button className="crumb" onClick={() => pick(c.executionArn)}>{lastPart(c.executionArn)}</button></td><td className={tone(c.status)}>{words[c.status]}</td><td>{took(c.startDate, c.stopDate)}</td></tr>)}</tbody></table></div>}
    </section>
  )
}
