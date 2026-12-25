import { useEffect, useState } from 'react'
import * as api from './api'
import { Copy, message } from './ui'

const about: Record<string, [string, string]> = {
  kafka: ['Kafka', 'Amazon MSK'],
  opensearch: ['OpenSearch', 'Amazon OpenSearch Service'],
  postgres: ['PostgreSQL', 'RDS and Aurora'],
  mysql: ['MySQL', 'RDS and Aurora'],
  valkey: ['Valkey (Redis-compatible)', 'ElastiCache and MemoryDB'],
  rabbitmq: ['RabbitMQ', 'Amazon MQ'],
}

export function Addons() {
  const [list, setList] = useState<api.Addon[]>([])
  const [error, setError] = useState('')
  useEffect(() => {
    const load = () => api.listAddons().then(l => { setList(l); setError('') }, e => setError(message(e)))
    load()
    const timer = setInterval(load, 5000)
    return () => clearInterval(timer)
  }, [])
  const off = list.filter(a => !a.running).map(a => a.name)
  return (
    <div className="page">
      <h1>Add-ons</h1>
      <p className="lede">Real servers that stand in for AWS's managed ones. Your code connects to them directly. The AWS calls that create and manage clusters are not built yet.</p>
      {error && <p className="error" role="alert">{error}</p>}
      <ul className="addons">
        {list.map(a => (
          <li key={a.name}>
            <header><h2>{about[a.name]?.[0] ?? a.name}</h2><span className={a.running ? 'good' : 'hint'}>{a.running ? 'Running' : 'Off'}</span></header>
            <p className="hint">Stands in for {about[a.name]?.[1]}</p>
            {a.running && <dl>
              <div><dt>From your computer</dt><dd><code>{a.address}</code><Copy text={a.address} /></dd></div>
              <div><dt>From a container on the stuntstack network</dt><dd><code>{a.container_address}</code><Copy text={a.container_address} /></dd></div>
            </dl>}
          </li>
        ))}
      </ul>
      {off.length > 0 && <p className="hint">To turn others on, run <code>bash install.sh</code> again and choose them.</p>}
    </div>
  )
}
