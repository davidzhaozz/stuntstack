import { useCallback, useState, type CSSProperties } from 'react'
import * as api from './api'
import { Browse, message, usePoll } from './ui'

const took = (s: number) => (s >= 1 ? `${s.toFixed(2)} s` : `${Math.max(s * 1000, 0).toFixed(s < 0.01 ? 1 : 0)} ms`)
const title = (t: api.TraceSummary) => t.Http?.HttpURL ? `${t.Http.HttpMethod ?? ''} ${t.Http.HttpURL.replace(/^\w+:\/\/[^/]+/, '') || '/'}` : t.EntryPoint?.Name ?? t.Id
const started = (id: string) => new Date(parseInt(id.split('-')[1], 16) * 1000).toLocaleTimeString()

export const Xray = ({ id }: { id: string }) => (
  <Browse title="Traces" path="xray" chosen={id} list={() => api.listTraces('')} idOf={t => t.Id} label={title} note={t => `${started(t.Id)}, ${took(t.Duration)}${t.HasFault ? ', failed' : t.HasThrottle ? ', throttled' : t.HasError ? ', error' : ''}`}
    empty="No traces in the last six hours. Turn on active tracing for a function or an API stage, or use the X-Ray SDK." choose="Choose a trace to see where its time went.">
    {t => <View key={t.Id} id={t.Id} name={title(t)} />}
  </Browse>
)

type Row = { s: api.Segment; depth: number }
/** Puts every part under the one that called it. */
function rows(all: api.Segment[]): Row[] {
  const out: Row[] = []
  const ids = new Set<string>()
  const collect = (s: api.Segment) => { ids.add(s.id); s.subsegments?.forEach(collect) }
  all.forEach(collect)
  const add = (s: api.Segment, depth: number) => {
    out.push({ s, depth })
    ;[...(s.subsegments ?? []), ...all.filter(x => x.parent_id === s.id)].sort((a, b) => a.start_time - b.start_time).forEach(c => add(c, depth + 1))
  }
  all.filter(s => !s.parent_id || !ids.has(s.parent_id)).sort((a, b) => a.start_time - b.start_time).forEach(s => add(s, 0))
  return out
}

function View({ id, name }: { id: string; name: string }) {
  const [all, setAll] = useState<api.Segment[]>([])
  const [error, setError] = useState('')
  const [chosen, setChosen] = useState('')
  usePoll(useCallback(() => { api.getTrace(id).then(s => { setAll(s); setError('') }, e => setError(message(e))) }, [id]))
  const list = rows(all)
  const from = Math.min(...list.map(r => r.s.start_time)), to = Math.max(...list.map(r => r.s.end_time ?? r.s.start_time))
  const span = to - from || 0.001
  const picked = list.find(r => r.s.id === chosen)?.s
  const { subsegments: _, ...shown } = picked ?? { subsegments: [] }
  return (
    <section className="agent" aria-label={name}>
      <header><div><h2>{name}</h2><p className="hint key">{id}</p></div></header>
      {error && <p className="error" role="alert">{error}</p>}
      {list.length > 0 && <div className="trace">
        <p className="ruler" aria-hidden="true"><span>0</span><span>{took(span / 2)}</span><span>{took(span)}</span></p>
        <ul>{list.map(({ s, depth }) => {
          const time = (s.end_time ?? to) - s.start_time
          const bad = s.fault ? 'Failed' : s.throttle ? 'Throttled' : s.error ? 'Error' : ''
          return (
            <li key={s.id}><button aria-pressed={s.id === chosen} onClick={() => setChosen(s.id === chosen ? '' : s.id)}>
              <span className="who" style={{ '--depth': depth } as CSSProperties}><strong>{s.name}</strong>{s.origin && <small>{s.origin.replace('AWS::', '')}</small>}</span>
              <span className="track"><i className={bad ? 'bad' : ''} style={{ left: `${(s.start_time - from) / span * 100}%`, width: `${time / span * 100}%` }} /></span>
              <span className="took">{s.in_progress ? 'Running' : took(time)}{bad && <small className="error">{bad}</small>}</span>
            </button></li>
          )
        })}</ul>
      </div>}
      {picked ? <><h3>{picked.name}</h3><pre>{JSON.stringify(shown, null, 2)}</pre></> : list.length > 0 && <p className="hint">Choose a bar for its details.</p>}
    </section>
  )
}
