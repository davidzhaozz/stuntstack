import { StrictMode, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import * as api from './api'
import { Addons } from './Addons'
import { AgentCore } from './AgentCore'
import { Bedrock } from './Bedrock'
import { Cfn } from './Cfn'
import { Dynamo } from './Dynamo'
import { Ecr } from './Ecr'
import { Ecs } from './Ecs'
import { Elb } from './Elb'
import { Sfn } from './Sfn'
import { Events } from './Events'
import { Sns } from './Sns'
import { Sqs } from './Sqs'
import { Gateway } from './Gateway'
import { Lambda } from './Lambda'
import { Logs } from './Logs'
import { Xray } from './Xray'
import { Iam } from './Iam'
import { Identity } from './Identity'
import { Kms } from './Kms'
import { Parameters, Secrets } from './Secrets'
import { Memory } from './Memory'
import { Models } from './Models'
import { S3 } from './S3'
import { Tools } from './Tools'
import { Find } from './Find'
import { Connect, Home } from './Home'
import { Icon, groups, service, services, type Thing } from './services'
import { Link, message, useKept } from './ui'
import './style.css'

const POLL = 6000

/** What exists in each service, for the counts and the finder. */
function useThings() {
  const [things, setThings] = useState<Record<string, Thing[]>>({})
  useEffect(() => {
    let current = true
    const load = async () => {
      if (document.hidden) return
      const all = await Promise.all(services.map(async s => [s.id, await s.list().catch(() => null)] as const))
      if (current) setThings(old => Object.fromEntries(all.map(([id, list]) => [id, list ?? old[id] ?? []])))
    }
    load()
    const t = setInterval(load, POLL)
    document.addEventListener('visibilitychange', load)
    return () => { current = false; clearInterval(t); document.removeEventListener('visibilitychange', load) }
  }, [])
  return things
}

function App() {
  const [path, setPath] = useState(location.pathname)
  const [settings, setSettings] = useState<api.Settings | null>(null)
  const [error, setError] = useState('')
  useEffect(() => {
    const move = () => setPath(location.pathname)
    addEventListener('popstate', move)
    api.getSettings().then(setSettings, e => setError(message(e)))
    return () => removeEventListener('popstate', move)
  }, [])
  const [page = '', raw = ''] = path.replace(/^\/_console\/?/, '').split('/')
  const arg = decodeURIComponent(raw)
  const current = (p: string) => (page === p ? 'page' as const : undefined)
  const cloud = settings?.provider === 'bedrock'
  const things = useThings()
  const [finding, setFinding] = useState(false)
  const [menu, setMenu] = useState(false)
  const [theme, setTheme] = useKept('theme', 'light dark')
  useEffect(() => { document.documentElement.style.colorScheme = theme }, [theme])
  useEffect(() => setMenu(false), [path])
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      const typing = (e.target as Element).closest?.('input, textarea, select, dialog')
      if ((e.key === 'k' && (e.metaKey || e.ctrlKey)) || (e.key === '/' && !typing)) { e.preventDefault(); if (!document.querySelector('dialog[open]')) setFinding(true) }
    }
    addEventListener('keydown', key)
    return () => removeEventListener('keydown', key)
  }, [])
  useEffect(() => { document.querySelector('.side nav [aria-current]')?.scrollIntoView({ block: 'nearest' }) }, [page])
  const mac = navigator.platform.startsWith('Mac')
  useEffect(() => {
    const s = service(page)
    document.title = [arg && !arg.startsWith('arn:') ? arg : '', s?.name, 'Stuntstack'].filter(Boolean).join(', ')
  }, [page, arg])
  return (
    <>
      <div className={`side${menu ? ' open' : ''}`}>
        <div className="top">
          <Link to="" className="brand"><svg viewBox="0 0 24 24" aria-hidden="true"><path className="far" d="M12 3l9 4.5-9 4.5-9-4.5z" /><path d="M3 12l9 4.5 9-4.5M3 16.5 12 21l9-4.5" /></svg>Stuntstack</Link>
          <button className="menu" aria-expanded={menu} onClick={() => setMenu(!menu)}>Menu</button>
        </div>
        <button className="finder" onClick={() => setFinding(true)} aria-keyshortcuts="Meta+K Control+K"><span>Find anything</span><kbd>{mac ? '⌘K' : 'Ctrl K'}</kbd></button>
        <nav aria-label="Services">
          <Link to="" aria-current={current('')}>Home</Link>
          <Link to="connect" aria-current={current('connect')}>Connect your code</Link>
          {groups.map(g => <section key={g}><h2>{g}</h2>
            {services.filter(s => s.group === g).map(s => <Link key={s.id} to={s.id} aria-current={current(s.id)}><Icon s={s} />{s.name}{!!things[s.id]?.length && <span className="n" aria-hidden="true">{things[s.id].length}</span>}</Link>)}
          </section>)}
          <section><h2>Setup</h2>
            <Link to="models" aria-current={current('models')}>Models</Link>
            <Link to="addons" aria-current={current('addons')}>Add-ons</Link>
          </section>
        </nav>
        <footer>
          <Link to="models" className={`where${cloud ? ' cloud' : ''}`}><strong>{cloud ? 'Models use AWS' : 'Everything is local'}</strong><span>{cloud ? 'Model calls go to Bedrock and cost money. All else stays here.' : 'Nothing here reaches AWS.'}</span></Link>
          <select aria-label="Colors" value={theme} onChange={e => setTheme(e.target.value)}><option value="light dark">Colors like my computer</option><option value="light">Light colors</option><option value="dark">Dark colors</option></select>
        </footer>
      </div>
      <main>
        {error && <p className="error pad" role="alert">{error}</p>}
        {page === '' && <Home things={things} model={settings} />}
        {page === 'connect' && <Connect />}
        {page === 'addons' && <Addons />}
        {page === 'lambda' && <Lambda name={arg} />}
        {page === 'ecs' && <Ecs name={arg} />}
        {page === 'states' && <Sfn name={arg} />}
        {page === 'cloudformation' && <Cfn name={arg} />}
        {page === 'ecr' && <Ecr name={arg} />}
        {page === 'elb' && <Elb name={arg} />}
        {page === 'apigateway' && <Gateway id={arg} />}
        {page === 'logs' && <Logs name={arg} />}
        {page === 'xray' && <Xray id={arg} />}
        {page === 's3' && <S3 bucket={arg} />}
        {page === 'bedrock' && settings && <Bedrock settings={settings} />}
        {page === 'sqs' && <Sqs name={arg} />}
        {page === 'dynamodb' && <Dynamo name={arg} />}
        {page === 'secrets' && <Secrets name={arg} />}
        {page === 'parameters' && <Parameters name={arg} />}
        {page === 'kms' && <Kms id={arg} />}
        {page === 'iam' && <Iam arn={arg} />}
        {page === 'sns' && <Sns name={arg} />}
        {page === 'events' && <Events name={arg} />}
        {page === 'agentcore' && <AgentCore id={arg} />}
        {page === 'memory' && <Memory id={arg} />}
        {page === 'gateways' && <Tools id={arg} />}
        {page === 'identity' && <Identity />}
        {page === 'models' && settings && <Models settings={settings} onSaved={setSettings} />}
        {!['', 'connect', 'models', 'addons'].includes(page) && !service(page) && <div className="page"><h1>Page not found</h1><p><Link to="">Go to the home page</Link></p></div>}
      </main>
      {finding && <Find things={things} onClose={() => setFinding(false)} />}
    </>
  )
}

createRoot(document.getElementById('root')!).render(<StrictMode><App /></StrictMode>)
