import { useCallback, useState } from 'react'
import * as api from './api'
import { Icon, groups, serviceOfCall, services, type Thing } from './services'
import { Copy, Link, Snippet, usePoll } from './ui'

const address = () => location.origin.replace('localhost', '127.0.0.1')
const settings = () => `export AWS_ENDPOINT_URL=${address()}\nexport AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1\nexport AWS_ACCESS_KEY_ID=test\nexport AWS_SECRET_ACCESS_KEY=test`

function useCalls() {
  const [all, setAll] = useState<{ total: number; calls: api.SdkCall[] } | null>(null)
  usePoll(useCallback(() => { api.listSdkCalls().then(setAll, () => {}) }, []))
  return all
}

const ago = (iso: string) => {
  const s = Math.max(0, Math.round((Date.now() - +new Date(iso)) / 1000))
  return s < 5 ? 'now' : s < 60 ? `${s} s ago` : s < 3600 ? `${Math.floor(s / 60)} min ago` : new Date(iso).toLocaleTimeString(undefined, { timeStyle: 'short' })
}

/** Folds the same call made many times in a row into one line. */
function fold(calls: api.SdkCall[]) {
  const out: { call: api.SdkCall; times: number }[] = []
  for (const call of calls) {
    const last = out[out.length - 1]
    if (last && last.call.service === call.service && last.call.operation === call.operation && last.call.status === call.status) last.times++
    else out.push({ call, times: 1 })
  }
  return out
}

function Calls({ calls }: { calls: api.SdkCall[] }) {
  const [failed, setFailed] = useState(false)
  const shown = fold(failed ? calls.filter(c => c.status >= 400) : calls).slice(0, 40)
  return <>
    <div className="tabs" role="group" aria-label="Which calls"><button aria-pressed={!failed} onClick={() => setFailed(false)}>All</button><button aria-pressed={failed} onClick={() => setFailed(true)}>Failed</button></div>
    {!shown.length && <p className="hint">No call has failed.</p>}
    <ol className="calls">{shown.map(({ call: c, times }) => {
      const s = serviceOfCall(c.service)
      return (
        <li key={c.id} className={c.status >= 400 ? 'bad' : undefined}>
          {s ? <Icon s={s} /> : <span className="mark" />}
          <div><strong>{s ? <Link to={s.id}>{c.operation}</Link> : c.operation}</strong>{times > 1 && <span className="times">{times} times</span>}
            <p className="hint">{s?.name ?? c.service}, {c.ms} ms, {ago(c.at)}</p>
            {c.status >= 400 && <p className="error">{c.error ?? `Status ${c.status}`}</p>}</div>
        </li>
      )
    })}</ol>
  </>
}

export function Home({ things, model }: { things: Record<string, Thing[]>; model: api.Settings | null }) {
  const all = useCalls()
  const noModel = model?.provider === 'ollama' && !model.ollama_model
  return (
    <div className="home">
      <div className="board">
        <header><h1>Everything running here</h1>
          <p className="arn"><span className="live" />Your code connects to <code>{address()}</code><Copy text={address()} /></p></header>
        {noModel && <p className="notice"><span>No AI model is set up yet. Bedrock, agents and learning from conversations need one.</span><Link to="models" className="button">Set up a model</Link></p>}
        {groups.map(g => (
          <section key={g} aria-label={g}><h2>{g}</h2>
            <ul className="tiles">{services.filter(s => s.group === g).map(s => {
              const mine = things[s.id] ?? []
              return <li key={s.id}><Link to={s.id}><Icon s={s} big /><span><strong>{s.name}</strong><span className="hint">{s.what}</span></span>{mine.length > 0 && <span className="count-of">{mine.length}<small> {mine.length === 1 ? s.one : s.many}</small></span>}</Link></li>
            })}</ul>
          </section>
        ))}
      </div>
      <section className="feed" aria-label="Calls from your code">
        <h2>Calls from your code</h2>
        {all && !all.calls.length && <div className="waiting">
          <p>Waiting for the first call. Set these in your terminal, then run your program:</p>
          <div className="snippet"><header><span>Terminal</span><Copy text={settings()} /></header><pre>{settings()}</pre></div>
          <p><Link to="connect">See Python and TypeScript examples</Link></p>
        </div>}
        {all && all.calls.length > 0 && <Calls calls={all.calls} />}
      </section>
    </div>
  )
}

export function Connect() {
  const all = useCalls()
  const last = all?.calls[0]
  return (
    <div className="page">
      <header className="title"><div><h1>Connect your code</h1><p className="lede">Write your code as you would for AWS. These settings send its calls here instead.</p></div></header>
      <section><h2>1. Set these in your terminal or .env file</h2>
        <Snippet code={{ 'macOS and Linux': settings(), PowerShell: settings().replace(' AWS_DEFAULT', '\nexport AWS_DEFAULT').replace(/export (\w+)=(.*)/g, '$env:$1 = "$2"') }} /></section>
      <section><h2>2. Run something</h2>
        <Snippet code={{
          Python: 'import boto3\n\ns3 = boto3.client("s3")\nprint(s3.list_buckets()["Buckets"])',
          TypeScript: `import { ListBucketsCommand, S3Client } from '@aws-sdk/client-s3'\n\nconst s3 = new S3Client({})\nconsole.log((await s3.send(new ListBucketsCommand({}))).Buckets)`,
          'AWS CLI': 'aws s3 ls',
        }} /></section>
      <section><h2>3. See it arrive</h2>
        {last ? <p className="good" role="status">Connected. The latest call was {last.operation} to {serviceOfCall(last.service)?.name ?? last.service}, {ago(last.at)}. <Link to="">See all calls</Link></p>
          : <p className="hint" role="status"><span className="live wait" />Waiting for the first call. This page updates by itself.</p>}</section>
    </div>
  )
}
