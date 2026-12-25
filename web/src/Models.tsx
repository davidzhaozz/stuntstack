import { useEffect, useState } from 'react'
import * as api from './api'
import { message, size } from './ui'

export function Models({ settings, onSaved }: { settings: api.Settings; onSaved: (s: api.Settings) => void }) {
  const [s, setS] = useState(settings)
  const [check, setCheck] = useState<api.Check | 'busy' | null>(null)
  const [test, setTest] = useState<api.ToolTest | 'busy' | null>(null)
  const [note, setNote] = useState('')
  const [map, setMap] = useState(Object.entries(settings.model_map).map(([k, v]) => `${k} = ${v}`).join('\n'))
  const set = (p: Partial<api.Settings>) => { setS({ ...s, ...p }); setNote(''); setTest(null) }
  const runCheck = async (url: string) => {
    setCheck('busy')
    setCheck(await api.checkOllama(url).catch(e => ({ ok: false as const, error: message(e) })))
  }
  useEffect(() => { if (settings.provider === 'ollama') runCheck(settings.ollama_url) }, [settings])
  const models = check && check !== 'busy' && check.ok ? check.models : []

  return (
    <form className="page" onSubmit={async e => {
      e.preventDefault()
      try {
        const pairs = map.split('\n').map(l => l.trim()).filter(Boolean).map(l => l.split('=').map(p => p.trim()))
        const bad = pairs.find(p => p.length !== 2 || !p[0] || !p[1])
        if (bad) throw new Error(`"${bad.join(' = ')}" should look like: Bedrock model ID = Ollama model`)
        onSaved(await api.saveSettings({ ...s, model_map: Object.fromEntries(pairs) })); setNote('Saved') } catch (e) { setNote(message(e)) }
    }}>
      <h1>Models</h1>
      <p className="lede">Choose what answers when your agents call Bedrock.</p>
      <fieldset>
        <legend>Where models run</legend>
        <label className="choice"><input type="radio" name="p" checked={s.provider === 'ollama'} onChange={() => { set({ provider: 'ollama' }); runCheck(s.ollama_url) }} />
          <span><strong>Ollama</strong>Free, and nothing leaves your network.</span></label>
        <label className="choice"><input type="radio" name="p" checked={s.provider === 'bedrock'} onChange={() => set({ provider: 'bedrock' })} />
          <span><strong>AWS Bedrock</strong>Real models, billed to your AWS account.</span></label>
      </fieldset>
      {s.provider === 'ollama' ? <>
        <label>Ollama address
          <span className="inline">
            <input value={s.ollama_url} onChange={e => { set({ ollama_url: e.target.value }); setCheck(null) }} />
            <button type="button" disabled={check === 'busy'} onClick={() => runCheck(s.ollama_url)}>{check === 'busy' ? 'Checking' : 'Check connection'}</button>
          </span>
        </label>
        {check && check !== 'busy' && (check.ok
          ? <p className="good" role="status">Ollama {check.version} is running with {check.models.length} {check.models.length === 1 ? 'model' : 'models'}.</p>
          : <p className="error" role="alert">{check.error}</p>)}
        <label>Model
          <select value={s.ollama_model ?? ''} onChange={e => set({ ollama_model: e.target.value || null })}>
            <option value="">Not chosen</option>
            {s.ollama_model && !models.some(m => m.name === s.ollama_model) && <option>{s.ollama_model}</option>}
            {models.map(m => <option key={m.name} value={m.name}>{m.name} ({size(m.size)})</option>)}
          </select>
        </label>
        <div className="inline">
          <button type="button" disabled={!s.ollama_model || test === 'busy'} onClick={async () => {
            setTest('busy')
            setTest(await api.testModel(s.ollama_url, s.ollama_model!).catch(e => ({ ok: false, error: message(e), ms: 0 })))
          }}>{test === 'busy' ? 'Testing' : 'Test model'}</button>
          {test && test !== 'busy' && (test.ok
            ? <span className={test.tool_call ? 'good' : 'error'} role="status">{test.tool_call ? `Works with tools (${(test.ms / 1000).toFixed(1)}s)` : 'It answered without using the tool, so agents may not work well with it.'}</span>
            : <span className="error" role="alert">{test.error}</span>)}
        </div>
        <label>Context size, in tokens
          <input type="number" min={1024} step={1024} value={s.ollama_context} onChange={e => set({ ollama_context: +e.target.value })} />
        </label>
        <p className="hint">Ollama silently drops anything longer than this. Larger sizes need more memory.</p>
        <label>Use a different local model for some Bedrock models
          <textarea rows={3} value={map} onChange={e => { setMap(e.target.value); setNote('') }} placeholder="amazon.nova-lite-v1:0 = qwen3:4b" spellCheck={false} />
        </label>
      </> : <>
        <label>AWS profile<input value={s.aws_profile ?? ''} placeholder="default" onChange={e => set({ aws_profile: e.target.value || null })} /></label>
        <label>Region<input value={s.aws_region ?? ''} placeholder="us-east-1" onChange={e => set({ aws_region: e.target.value || null })} /></label>
        <p className="hint">Only the profile name is saved, never your keys. The emulator can only read your AWS sign-in if you chose Bedrock in <code>bash install.sh</code>.</p>
      </>}
      <div className="inline"><button className="primary">Save</button><span role="status">{note}</span></div>
    </form>
  )
}
