import { useCallback, useState } from 'react'
import * as api from './api'
import { Browse, Dialog, message, size, usePoll } from './ui'

const spans: [string, number][] = [['Last 5 minutes', 5], ['Last hour', 60], ['Last day', 1440], ['Everything', 0]]

export const Logs = ({ name }: { name: string }) => (
  <Browse title="Log groups" path="logs" chosen={name} list={api.listLogGroups} idOf={g => g.logGroupName} label={g => g.logGroupName} note={g => size(g.storedBytes)}
    empty="No logs yet. Functions write here when they run." choose="Choose a log group to read it.">
    {(g, reload) => <View group={g} reload={reload} />}
  </Browse>
)

function View({ group: g, reload }: { group: api.LogGroup; reload: () => void }) {
  const [events, setEvents] = useState<api.LogEvent[] | null>(null)
  const [minutes, setMinutes] = useState(60)
  const [text, setText] = useState('')
  const [pattern, setPattern] = useState('')
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState(false)
  usePoll(useCallback(() => {
    api.findLogs(g.logGroupName, minutes ? Date.now() - minutes * 60000 : 0, pattern).then(e => { setEvents(e.reverse()); setError('') }, e => setError(message(e)))
  }, [g.logGroupName, minutes, pattern]))
  return (
    <section className="agent" aria-label={g.logGroupName}>
      <header>
        <div><h2>{g.logGroupName}</h2><p className="hint">{g.retentionInDays ? `Kept for ${g.retentionInDays} days` : 'Kept until you delete it'}. New lines appear at the top.</p></div>
        <button onClick={() => setDeleting(true)}>Delete log group</button>
      </header>
      <form className="inline" onSubmit={e => { e.preventDefault(); setPattern(text) }}>
        <input aria-label="Filter" value={text} onChange={e => setText(e.target.value)} placeholder={'Words, or a pattern such as { $.level = "error" }'} spellCheck={false} />
        <select aria-label="Time" value={minutes} onChange={e => setMinutes(Number(e.target.value))}>{spans.map(([k, v]) => <option key={v} value={v}>{k}</option>)}</select>
        <button>Filter</button>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      {events?.length === 0 && <p className="hint">Nothing {pattern ? 'matches' : 'was written'} in this time.</p>}
      {events && events.length > 0 && <div className="scrollx"><table className="plain logs"><thead><tr><th>Time</th><th>Message</th></tr></thead><tbody>
        {events.map(e => <tr key={e.eventId} title={e.logStreamName}><td>{new Date(e.timestamp).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit', fractionalSecondDigits: 3 })}</td><td><code>{e.message.trimEnd()}</code></td></tr>)}
      </tbody></table></div>}
      {events?.length === 500 && <p className="hint">Showing the newest 500. Filter or shorten the time to see others.</p>}
      {deleting && <Dialog danger title={`Delete ${g.logGroupName}?`} action="Delete log group" onClose={() => setDeleting(false)} onSubmit={async () => { await api.deleteLogGroup(g.logGroupName); reload() }}><p>All its lines are deleted. This cannot be undone.</p></Dialog>}
    </section>
  )
}
