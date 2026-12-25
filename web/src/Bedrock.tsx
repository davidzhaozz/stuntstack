import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Link, message, when } from './ui'

export function Bedrock({ settings }: { settings: api.Settings }) {
  const [model, setModel] = useState('anthropic.claude-sonnet-4-20250514-v1:0')
  const [talk, setTalk] = useState<api.Message[]>([])
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [calls, setCalls] = useState<api.Call[]>([])
  const load = useCallback(() => { api.listCalls().then(setCalls, e => setError(message(e))) }, [])
  useEffect(() => { load(); const t = setInterval(load, 4000); return () => clearInterval(t) }, [load])
  const cloud = settings.provider === 'bedrock'

  async function send(e: FormEvent) {
    e.preventDefault()
    const next: api.Message[] = [...talk, { role: 'user', content: [{ text }] }]
    setBusy(true)
    setError('')
    setTalk(next)
    setText('')
    try { setTalk([...next, (await api.converse(model, next)).output.message]) } catch (e) { setError(message(e)); setTalk(talk); setText(text) }
    setBusy(false)
    load()
  }

  return (
    <div className="page wide">
      <h1>Bedrock</h1>
      <p className="lede">
        {cloud ? 'Calls go to AWS Bedrock and are billed to your account.' : settings.ollama_model ? <>Calls are answered by <strong>{settings.ollama_model}</strong> in Ollama, whichever Bedrock model your code asks for.</> : 'No local model is chosen yet.'} <Link to="models">Change this under Models</Link>
      </p>
      <section className="chat" aria-label="Try a model">
        <label>Model ID<input value={model} onChange={e => setModel(e.target.value)} /></label>
        <div className="talk" aria-live="polite">
          {talk.map((m, i) => <p key={i} className={m.role}>{m.content.map(c => c.text).filter(Boolean).join('\n')}</p>)}
          {busy && <p className="hint">Waiting for the model. The first answer can take a minute while it loads.</p>}
        </div>
        {error && <p className="error" role="alert">{error}</p>}
        <form className="inline" onSubmit={send}>
          <input aria-label="Message" value={text} onChange={e => setText(e.target.value)} placeholder="Ask something" required />
          <button className="primary" disabled={busy}>Send</button>
          {talk.length > 0 && <button type="button" onClick={() => setTalk([])}>Clear</button>}
        </form>
      </section>
      <h2>Recent calls</h2>
      {calls.length === 0 ? <p className="hint">Calls from your code will show up here.</p> : (
        <div className="scrollx"><table className="plain">
          <thead><tr><th>Time</th><th>Asked for</th><th>Answered by</th><th className="num">Tokens in</th><th className="num">Tokens out</th><th className="num">Seconds</th></tr></thead>
          <tbody>{calls.map((c, i) => (
            <tr key={i}><td>{when(c.at)}</td><td>{c.model_id}</td><td>{c.error ? <span className="error">{c.error}</span> : c.answered_by}</td>
              <td className="num">{c.input_tokens || ''}</td><td className="num">{c.output_tokens || ''}</td><td className="num">{(c.ms / 1000).toFixed(1)}</td></tr>
          ))}</tbody>
        </table></div>
      )}
    </div>
  )
}
