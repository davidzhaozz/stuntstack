import { useCallback, useState, type FormEvent } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, day, message, open, usePoll } from './ui'

const kinds: Record<string, [string, string]> = {
  semanticMemoryStrategy: ['Facts', 'What was said about the user and their world'],
  userPreferenceMemoryStrategy: ['Preferences', 'What the user likes and usually chooses'],
  summaryMemoryStrategy: ['Summaries', 'A running summary of each session'],
  episodicMemoryStrategy: ['Episodes', 'What worked in earlier tasks, and general advice from it'],
}
const typeNames: Record<string, string> = { SEMANTIC: 'Facts', USER_PREFERENCE: 'Preferences', SUMMARIZATION: 'Summaries', EPISODIC: 'Episodes', CUSTOM: 'Custom' }

export const Memory = ({ id }: { id: string }) => (
  <Browse title="Memories" path="memory" chosen={id} list={api.listMemories} idOf={m => m.id} label={m => m.id.slice(0, -11)} note={m => `Created ${day(m.createdAt)}`}
    create="Create memory" onCreate={(close, reload) => <Create onClose={close} onDone={i => { reload(); open('memory', i) }} />} empty="No memories yet. Create one here or from your code." choose="Choose a memory to see its conversations and what it learned.">
    {(m, reload) => <View id={m.id} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (id: string) => void }) {
  const [name, setName] = useState('')
  const [days, setDays] = useState('90')
  const [chosen, setChosen] = useState(['semanticMemoryStrategy'])
  return (
    <Dialog title="Create memory" action="Create memory" onClose={onClose} onSubmit={async () => onDone(await api.createMemory(name, +days, chosen))}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="my_memory" /></label>
      <label>Days to keep conversations<input type="number" min={3} max={3650} value={days} onChange={e => setDays(e.target.value)} /></label>
      <fieldset><legend>What to learn from conversations</legend>
        {Object.entries(kinds).map(([k, [title, about]]) => <label key={k} className="choice"><input type="checkbox" checked={chosen.includes(k)} onChange={e => setChosen(c => e.target.checked ? [...c, k] : c.filter(x => x !== k))} /><span><strong>{title}</strong><span className="hint">{about}</span></span></label>)}
      </fieldset>
      <p className="hint">Learning uses the model chosen on the Models page. Conversations are kept with or without it.</p>
    </Dialog>
  )
}

function View({ id, reload }: { id: string; reload: () => void }) {
  const [m, setM] = useState<api.MemoryDetail | null>(null)
  const [state, setState] = useState<api.MemoryState>({ records: [], waiting: [], jobs: [] })
  const [talks, setTalks] = useState<{ actorId: string; sessionId: string }[]>([])
  const [talk, setTalk] = useState('')
  const [events, setEvents] = useState<api.MemoryEvent[]>([])
  const [query, setQuery] = useState('')
  const [found, setFound] = useState<api.MemoryRecord[] | null>(null)
  const [said, setSaid] = useState({ actor: 'user-1', session: 'session-1', role: 'USER', text: '' })
  const [error, setError] = useState('')
  const [removing, setRemoving] = useState(false)
  const load = useCallback(async () => {
    try {
      const [m, state, actors] = await Promise.all([api.getMemory(id), api.memoryState(id), api.listActors(id)])
      const talks = (await Promise.all(actors.map(a => api.listTalks(id, a.actorId)))).flat()
      setM(m); setState(state); setTalks(talks)
      const at = talk || (talks[0] ? JSON.stringify([talks[0].actorId, talks[0].sessionId]) : '')
      if (at) { const [actor, session] = JSON.parse(at); setEvents(await api.listTalk(id, actor, session)) }
    } catch (e) { setError(message(e)) }
  }, [id, talk])
  usePoll(load)
  const run = (work: Promise<unknown>) => work.then(() => { setError(''); return load() }, e => setError(message(e)))
  const say = (e: FormEvent) => { e.preventDefault(); run(api.addMessage(id, said.actor, said.session, said.role, said.text).then(() => { setTalk(JSON.stringify([said.actor, said.session])); setSaid(s => ({ ...s, text: '' })) })) }
  const search = (e: FormEvent) => { e.preventDefault(); if (!query) return setFound(null); api.searchMemory(id, query).then(r => { setFound(r); setError('') }, e => setError(message(e))) }
  if (!m) return <section className="agent"><p className="error">{error}</p></section>
  const learned = (r: api.MemoryRecord) => typeNames[m.strategies.find(s => s.strategyId === r.memoryStrategyId)?.type ?? ''] ?? 'Added by your code'
  const records = found ?? state.records
  return (
    <section className="agent" aria-label={m.name}>
      <header><div><h2>{m.name}</h2><p className="hint">Keeps conversations for {m.eventExpiryDuration} days</p></div><button onClick={() => setRemoving(true)}>Delete memory</button></header>
      {error && <p className="error" role="alert">{error}</p>}
      <dl><div><dt>ID, for your code</dt><dd className="inline"><code>{m.id}</code><Copy text={m.id} /></dd></div></dl>
      {m.strategies.length > 0 && <div className="scrollx"><table className="plain"><thead><tr><th>Learns</th><th>Name</th><th>Stored in</th></tr></thead><tbody>{m.strategies.map(s => <tr key={s.strategyId}><td>{typeNames[s.type] ?? s.type}</td><td>{s.name}</td><td><code>{s.namespaces.join(' ')}</code></td></tr>)}</tbody></table></div>}
      {!m.strategies.length && <p>It keeps conversations, and learns nothing from them.</p>}

      <h3>Conversations</h3>
      {talks.length > 0 && <label>Session<select value={talk} onChange={e => setTalk(e.target.value)}>{talks.map(t => { const v = JSON.stringify([t.actorId, t.sessionId]); return <option key={v} value={v}>{t.actorId}, {t.sessionId}</option> })}</select></label>}
      {events.length > 0 && <div className="talk" aria-label="Messages">{events.flatMap(e => e.payload.map((p, i) => <p key={e.eventId + i} className={p.conversational?.role === 'USER' ? 'user' : 'assistant'}>{p.conversational ? p.conversational.content.text : JSON.stringify(p.blob)}{e.branch && e.branch.name !== 'main' && <span className="hint"> (branch {e.branch.name})</span>}</p>))}</div>}
      <details open={!talks.length}><summary>Add a message</summary>
        <form onSubmit={say}>
          <div className="pair">
            <label>Actor<input required value={said.actor} onChange={e => setSaid({ ...said, actor: e.target.value })} /></label>
            <label>Session ID<input required value={said.session} onChange={e => setSaid({ ...said, session: e.target.value })} /></label>
            <label>From<select value={said.role} onChange={e => setSaid({ ...said, role: e.target.value })}><option value="USER">User</option><option value="ASSISTANT">Assistant</option></select></label>
          </div>
          <label>Message<textarea required rows={2} value={said.text} onChange={e => setSaid({ ...said, text: e.target.value })} /></label>
          <div><button className="primary">Add message</button></div>
        </form>
      </details>

      <h3>What it learned</h3>
      <form className="inline" onSubmit={search}><input aria-label="Search what it learned" value={query} onChange={e => setQuery(e.target.value)} placeholder="Where does the user live?" /><button>Search</button>{found && <button type="button" onClick={() => { setFound(null); setQuery('') }}>Show all</button>}</form>
      {state.waiting.length > 0 && m.strategies.length > 0 && <p className="hint" role="status">Reading new messages…</p>}
      {state.jobs.map(j => <p key={j.jobID} className="inline"><span className="error">Could not learn from {j.actorId}, {j.sessionId}: {j.failureReason}</span><button className="small" onClick={() => run(api.retryJob(id, j.jobID))}>Try again</button></p>)}
      {!records.length && <p className="hint">{found ? 'Nothing found.' : 'Nothing yet.'}</p>}
      {records.length > 0 && <div className="scrollx"><table className="plain"><thead><tr><th>Memory</th><th>Kind</th>{found ? <th>Match</th> : <th>Learned</th>}<th></th></tr></thead><tbody>
        {records.map(r => <tr key={r.memoryRecordId}><td><pre className="cell">{r.content.text}</pre><code className="hint">{r.namespaces.join(' ')}</code></td><td>{learned(r)}</td><td>{found ? `${Math.round((r.score ?? 0) * 100)}%` : day(r.createdAt)}</td><td><button className="small" onClick={() => run(api.deleteRecord(id, r.memoryRecordId).then(() => setFound(f => f && f.filter(x => x !== r))))}>Delete</button></td></tr>)}
      </tbody></table></div>}
      {removing && <Dialog danger title={`Delete ${m.name}?`} action="Delete memory" onClose={() => setRemoving(false)} onSubmit={async () => { await api.deleteMemory(id); reload() }}><p>Its conversations and everything it learned are deleted too. This cannot be undone.</p></Dialog>}
    </section>
  )
}
