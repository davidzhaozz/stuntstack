import { useCallback, useState, type FormEvent } from 'react'
import * as api from './api'
import { Browse, Copy, Dialog, message, open, usePoll, when } from './ui'

const kindNames: Record<string, string> = { lambda: 'Function', openApiSchema: 'Web API', apiGateway: 'REST API here', mcpServer: 'MCP server', agentcoreRuntime: 'Agent' }
const stateNames: Record<string, string> = { READY: 'Ready', CREATING: 'Being added', UPDATING: 'Updating', SYNCHRONIZING: 'Reading its tools', FAILED: 'Failed', UPDATE_UNSUCCESSFUL: 'Update failed', SYNCHRONIZE_UNSUCCESSFUL: 'Its tools could not be read' }
const callers: Record<string, string> = { NONE: 'Anyone on this computer may call it', AWS_IAM: 'Callers must sign with AWS credentials', CUSTOM_JWT: 'Callers need a token from your sign-in provider' }

export const Tools = ({ id }: { id: string }) => (
  <Browse title="Gateways" path="gateways" chosen={id} list={api.listGateways} idOf={g => g.gatewayId} label={g => g.name} note={g => (g.authorizerType === 'NONE' ? 'Open to all callers' : g.authorizerType === 'AWS_IAM' ? 'AWS credentials' : 'Tokens')}
    create="Create gateway" onCreate={(close, reload) => <Create onClose={close} onDone={i => { reload(); open('gateways', i) }} />} empty="No gateways yet. A gateway offers functions and APIs to agents as tools." choose="Choose a gateway to see and try its tools.">
    {(g, reload) => <View g={g} reload={reload} />}
  </Browse>
)

function Create({ onClose, onDone }: { onClose: () => void; onDone: (id: string) => void }) {
  const [name, setName] = useState('')
  return (
    <Dialog title="Create gateway" action="Create gateway" onClose={onClose} onSubmit={async () => onDone(await api.createGateway(name))}>
      <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="my-tools" /></label>
      <p className="hint">It will be open to all callers on this computer. Use your code to require tokens.</p>
    </Dialog>
  )
}

const sample = JSON.stringify([{ name: 'get_weather', description: 'Weather in a city', inputSchema: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] } }], null, 2)
function AddTarget({ id, onClose, onDone }: { id: string; onClose: () => void; onDone: () => void }) {
  const [kind, setKind] = useState('lambda')
  const [name, setName] = useState('')
  const [where, setWhere] = useState('')
  const [schema, setSchema] = useState(sample)
  const save = async () => {
    const conf = kind === 'lambda' ? { lambda: { lambdaArn: where, toolSchema: { inlinePayload: JSON.parse(schema) } } } : kind === 'mcpServer' ? { mcpServer: { endpoint: where } } : { openApiSchema: { inlinePayload: schema } }
    await api.addTarget(id, name, conf)
    onDone()
  }
  return (
    <Dialog title="Add target" action="Add target" onClose={onClose} onSubmit={save}>
      <label>Kind<select value={kind} onChange={e => { setKind(e.target.value); setWhere(''); setSchema(e.target.value === 'lambda' ? sample : '') }}>{['lambda', 'mcpServer', 'openApiSchema'].map(k => <option key={k} value={k}>{kindNames[k]}</option>)}</select></label>
      <label>Name<input required value={name} onChange={e => setName(e.target.value)} placeholder="weather" /></label>
      {kind === 'lambda' && <label>Function ARN<input required value={where} onChange={e => setWhere(e.target.value)} placeholder="arn:aws:lambda:us-east-1:000000000000:function:my-fn" /></label>}
      {kind === 'mcpServer' && <label>Address<input required value={where} onChange={e => setWhere(e.target.value)} placeholder="http://localhost:8000/mcp" /></label>}
      {kind !== 'mcpServer' && <label>{kind === 'lambda' ? 'Tools' : 'OpenAPI description, in JSON or YAML'}<textarea required rows={9} value={schema} onChange={e => setSchema(e.target.value)} spellCheck={false} /></label>}
    </Dialog>
  )
}

/** An example of what a tool takes, to start from. */
const example = (t: api.Tool) => JSON.stringify(Object.fromEntries(Object.entries(t.inputSchema.properties ?? {}).filter(([k]) => t.inputSchema.required?.includes(k)).map(([k, v]) => [k, v.type === 'integer' || v.type === 'number' ? 1 : v.type === 'boolean' ? true : v.type === 'array' ? [] : v.type === 'object' ? {} : 'text'])), null, 2)

function View({ g, reload }: { g: api.ToolGateway; reload: () => void }) {
  const [targets, setTargets] = useState<api.ToolTarget[]>([])
  const [calls, setCalls] = useState<api.ToolCall[]>([])
  const [tool, setTool] = useState<api.Tool | null>(null)
  const [args, setArgs] = useState('')
  const [token, setToken] = useState('')
  const [answer, setAnswer] = useState<{ failed: boolean; text: string } | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'add' | 'delete'>('')
  const id = g.gatewayId
  const load = useCallback(() => { Promise.all([api.gatewayTargets(id), api.listToolCalls()]).then(([t, c]) => { setTargets(t); setCalls(c.filter(x => x.gateway === id)) }, e => setError(message(e))) }, [id])
  usePoll(load)
  const run = (work: Promise<unknown>) => work.then(() => { setError(''); load() }, e => setError(message(e)))
  const url = `${location.origin}/_gateway/${id}/mcp`
  async function call(e: FormEvent) {
    e.preventDefault()
    setBusy(true)
    try { setAnswer(await api.callTool(id, tool!.name, JSON.parse(args || '{}'), token)) } catch (e) { setAnswer({ failed: true, text: message(e) }) }
    setBusy(false)
    load()
  }
  const pretty = (s: string) => { try { return JSON.stringify(JSON.parse(s), null, 2) } catch { return s } }
  return (
    <section className="agent" aria-label={g.name}>
      <header><div><h2>{g.name}</h2><p className="hint">{callers[g.authorizerType] ?? g.authorizerType}</p></div><button onClick={() => setDialog('add')}>Add target</button><button onClick={() => setDialog('delete')}>Delete gateway</button></header>
      {error && <p className="error" role="alert">{error}</p>}
      <dl><div><dt>Address for MCP clients</dt><dd className="inline"><code>{url}</code><Copy text={url} /></dd></div></dl>
      {!targets.length && <p>It has no targets yet. A target is a function, a web API or another MCP server whose tools it offers.</p>}
      {targets.map(t => <div key={t.targetId} className="service">
        <div className="inline"><strong>{t.name}</strong><span className={t.status === 'READY' ? 'hint' : t.statusReasons ? 'error' : 'hint'}>{kindNames[t.kind] ?? t.kind}, {stateNames[t.status] ?? t.status}</span>
          {t.kind === 'mcpServer' && <button className="small" onClick={() => run(api.syncTarget(id, t.targetId))}>Read its tools again</button>}
          <button className="small" onClick={() => run(api.deleteTarget(id, t.targetId))}>Remove</button></div>
        {t.statusReasons?.map(r => <p key={r} className="error">{r}</p>)}
        {t.tools.length > 0 && <div className="scrollx"><table className="plain"><tbody>{t.tools.map(x => <tr key={x.name}><td><code>{x.name}</code></td><td style={{ whiteSpace: 'normal' }}>{x.description}</td><td><button className="small" onClick={() => { setTool(x); setArgs(example(x)); setAnswer(null) }}>Try it</button></td></tr>)}</tbody></table></div>}
      </div>)}
      {tool && <form onSubmit={call} aria-label="Try a tool"><h3>Try {tool.name}</h3>
        <label>Arguments, in JSON<textarea rows={5} value={args} onChange={e => setArgs(e.target.value)} spellCheck={false} /></label>
        {g.authorizerType === 'CUSTOM_JWT' && <label>Token<input required value={token} onChange={e => setToken(e.target.value)} autoComplete="off" /></label>}
        <div className="inline"><button className="primary" disabled={busy}>{busy ? 'Calling' : 'Call tool'}</button><button type="button" onClick={() => setTool(null)}>Close</button></div>
        {answer && <><h3 className={answer.failed ? 'error' : undefined}>{answer.failed ? 'It failed' : 'Answer'}</h3><pre aria-label="Answer">{pretty(answer.text)}</pre></>}
      </form>}
      {calls.length > 0 && <><h3>Latest calls</h3><div className="scrollx"><table className="plain"><thead><tr><th>Tool</th><th>When</th><th>Result</th></tr></thead><tbody>{calls.slice(0, 20).map(c => <tr key={c.id}><td>{c.tool ?? c.target}</td><td>{when(c.at)}</td><td>{c.error ? <span className="error cut" title={c.error}>{c.error}</span> : 'Answered'}</td></tr>)}</tbody></table></div></>}
      {dialog === 'add' && <AddTarget id={id} onClose={() => setDialog('')} onDone={load} />}
      {dialog === 'delete' && <Dialog danger title={`Delete ${g.name}?`} action="Delete gateway" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteGateway(id); reload() }}><p>Its targets are removed too. The functions and servers behind them stay.</p></Dialog>}
    </section>
  )
}
