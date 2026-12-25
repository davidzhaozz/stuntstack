import * as api from './api'
import { Browse, Copy, lastPart } from './ui'

export const Elb = ({ name }: { name: string }) => (
  <Browse title="Load balancers" path="elb" chosen={name} list={api.listBalancers} idOf={b => b.name} label={b => b.name} note={b => `${b.groups.flatMap(g => g.targets).filter(t => t.state === 'healthy').length} healthy targets`}
    empty="No load balancers yet. Create one from your code, the AWS CLI or CDK." choose="Choose a load balancer to see where its traffic goes.">
    {b => <View b={b} />}
  </Browse>
)

type Rule = api.Balancer['listeners'][0]['rules'][0]
const group = (arn: string) => arn.split('/')[1]
function when(r: Rule) {
  if (!r.Conditions.length) return 'Everything else'
  return r.Conditions.map(c => {
    const own = Object.values(c).find(v => v && typeof v === 'object' && 'Values' in v) as { HttpHeaderName?: string; Values: (string | { Key?: string; Value: string })[] } | undefined
    const values = (own?.Values ?? c.Values ?? []).map(v => typeof v === 'string' ? v : `${v.Key ? `${v.Key}=` : ''}${v.Value}`).join(' or ')
    const label = { 'path-pattern': 'Path', 'host-header': 'Host', 'http-request-method': 'Method', 'query-string': 'Query', 'source-ip': 'Address', 'http-header': `Header ${own?.HttpHeaderName}` }[c.Field] ?? c.Field
    return `${label} is ${values}`
  }).join(', and ')
}
function then(r: Rule) {
  const a = r.Actions[r.Actions.length - 1]
  if (a.Type === 'redirect') return `Redirects, ${a.RedirectConfig!.StatusCode.replace('HTTP_', '')}`
  if (a.Type === 'fixed-response') return `Answers ${a.FixedResponseConfig!.StatusCode}`
  const to = a.ForwardConfig?.TargetGroups ?? []
  return `Goes to ${to.map(g => group(g.TargetGroupArn) + (to.length > 1 ? ` (weight ${g.Weight ?? 1})` : '')).join(' and ')}`
}

function View({ b }: { b: api.Balancer }) {
  const url = `${location.origin}/_elb/${b.name}/`
  return (
    <section className="agent" aria-label={b.name}>
      <header><div><h2>{b.name}</h2><p className="hint key">{b.arn}</p></div><a className="button primary" href={url} target="_blank" rel="noreferrer">Open</a></header>
      <dl>
        <div><dt>Address for browsers and other programs</dt><dd className="inline"><code>{url}</code><Copy text={url} /></dd></div>
        <div><dt>DNS name, as your AWS code sees it</dt><dd className="inline"><code>{b.dns}</code><Copy text={b.dns} /></dd></div>
      </dl>
      {b.listeners.map(l => <div key={l.port} className="result"><h3>{l.protocol} on port {l.port}</h3>
        <div className="scrollx"><table className="plain"><thead><tr><th>Priority</th><th>When</th><th>Then</th></tr></thead><tbody>{l.rules.map(r => <tr key={r.Priority}><td>{r.Priority}</td><td>{when(r)}</td><td>{then(r)}</td></tr>)}</tbody></table></div></div>)}
      {!b.listeners.length && <p>It has no listener yet, so it answers 503.</p>}
      {b.groups.map(g => <div key={g.arn} className="result"><h3>Targets in {g.name}</h3>
        {!g.targets.length && <p className="hint">None. A service adds its tasks here when they start.</p>}
        {!!g.targets.length && <div className="scrollx"><table className="plain"><thead><tr><th>Address</th><th>State</th><th>Task</th><th>Reason</th></tr></thead><tbody>{g.targets.map(t => <tr key={`${t.id}:${t.port}:${t.task}`}><td>{t.id.startsWith('arn:') ? lastPart(t.id) : `${t.id}:${t.port}`}</td><td className={t.state === 'healthy' ? 'good' : t.state === 'unhealthy' ? 'error' : 'hint'}>{t.state}</td><td>{t.task ? lastPart(t.task).slice(0, 8) : ''}</td><td>{t.why.replace(/^\S+ ?/, '')}</td></tr>)}</tbody></table></div>}</div>)}
    </section>
  )
}
