import { useCallback, useEffect, useState, type FormEvent } from 'react'
import * as api from './api'
import { Dialog, Link, go, message, size, usePoll } from './ui'

const typeNames: Record<string, string> = { S: 'Text', N: 'Number', B: 'Binary' }

/** Turns {"M": {"a": {"N": "1"}}} into {"a": 1}, for reading only. */
function plain(v: api.Attr): unknown {
  const [kind, x] = Object.entries(v)[0]
  if (kind === 'M') return Object.fromEntries(Object.entries(x as api.Row).map(([k, v]) => [k, plain(v)]))
  if (kind === 'L') return (x as api.Attr[]).map(plain)
  // Large numbers stay as text, because the browser would round them.
  if (kind === 'N') return String(Number(x)) === x ? Number(x) : x
  if (kind === 'NULL') return null
  return x
}
const show = (v?: api.Attr) => { if (!v) return ''; const p = plain(v); return typeof p === 'string' ? p : JSON.stringify(p) }

export function Dynamo({ name }: { name: string }) {
  const [tables, setTables] = useState<string[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const load = useCallback(() => { api.listTables().then(t => { setTables(t); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  return (
    <div className="split">
      <section className="buckets" aria-label="Tables">
        <header><h1>Tables</h1><button className="primary" onClick={() => setCreating(true)}>Create table</button></header>
        {error && <p className="error" role="alert">{error}</p>}
        {tables?.length === 0 && <p className="hint">No tables yet. Create one here or from your code.</p>}
        <ul>{tables?.map(t => <li key={t}><Link to={`dynamodb/${t}`} aria-current={t === name ? 'page' : undefined}><strong>{t}</strong></Link></li>)}</ul>
      </section>
      {tables?.includes(name) ? <TableView key={name} name={name} onChange={load} /> : <section className="blank"><p>{name && tables ? 'This table does not exist.' : 'Choose a table to see its items.'}</p></section>}
      {creating && <Create onClose={() => setCreating(false)} onDone={n => { load(); go(`dynamodb/${n}`) }} />}
    </div>
  )
}

function Create({ onClose, onDone }: { onClose: () => void; onDone: (name: string) => void }) {
  const [name, setName] = useState('')
  const [hash, setHash] = useState<api.KeyField>({ name: '', type: 'S' })
  const [range, setRange] = useState<api.KeyField>({ name: '', type: 'S' })
  const type = (label: string, k: api.KeyField, set: (k: api.KeyField) => void) =>
    <label>{label}<select value={k.type} onChange={e => set({ ...k, type: e.target.value })}>{Object.entries(typeNames).map(([k, v]) => <option key={k} value={k}>{v}</option>)}</select></label>
  return (
    <Dialog title="Create table" action="Create table" onClose={onClose} onSubmit={async () => { await api.createTable(name, hash, range.name ? range : undefined); onDone(name) }}>
      <label>Name<input autoFocus required minLength={3} value={name} onChange={e => setName(e.target.value)} /></label>
      <div className="pair"><label>Partition key<input required value={hash.name} onChange={e => setHash({ ...hash, name: e.target.value })} /></label>{type('Partition key type', hash, setHash)}</div>
      <div className="pair"><label>Sort key, optional<input value={range.name} onChange={e => setRange({ ...range, name: e.target.value })} /></label>{type('Sort key type', range, setRange)}</div>
    </Dialog>
  )
}

function TableView({ name, onChange }: { name: string; onChange: () => void }) {
  const [table, setTable] = useState<api.Table | null>(null)
  const [items, setItems] = useState<api.Row[]>([])
  const [next, setNext] = useState<api.Row | undefined>()
  const [index, setIndex] = useState('')
  const [typed, setTyped] = useState('')
  const [partition, setPartition] = useState('')
  const [error, setError] = useState('')
  const [dialog, setDialog] = useState<'' | 'add' | 'delete' | { edit: api.Row } | { remove: api.Row }>('')

  const load = useCallback(async () => {
    try {
      const t = await api.getTable(name)
      const page = await api.readItems(t, index, partition)
      setTable(t); setItems(page.Items); setNext(page.LastEvaluatedKey); setError('')
    } catch (e) { setError(message(e)) }
  }, [name, index, partition])
  useEffect(() => { load() }, [load])
  const more = async () => {
    try { const page = await api.readItems(table!, index, partition, next); setItems([...items, ...page.Items]); setNext(page.LastEvaluatedKey) } catch (e) { setError(message(e)) }
  }
  if (!table) return <section className="agent"><p className="error">{error}</p></section>
  const keys = [...table.KeySchema].sort(a => (a.KeyType === 'HASH' ? -1 : 1)).map(k => k.AttributeName)
  const typeOf = (k: string) => typeNames[table.AttributeDefinitions.find(a => a.AttributeName === k)!.AttributeType].toLowerCase()
  const columns = [...keys, ...new Set(items.flatMap(i => Object.keys(i)).filter(k => !keys.includes(k)))].slice(0, 8)
  const indexes = [...(table.GlobalSecondaryIndexes ?? []), ...(table.LocalSecondaryIndexes ?? [])]
  const blank: api.Row = Object.fromEntries(table.KeySchema.map(k => { const t = table.AttributeDefinitions.find(a => a.AttributeName === k.AttributeName)!.AttributeType; return [k.AttributeName, { [t]: t === 'N' ? '1' : '' }] }))
  return (
    <section className="agent" aria-label={name}>
      <header>
        <div><h2>{name}</h2><p className="hint">{table.ItemCount} {table.ItemCount === 1 ? 'item' : 'items'}, {size(table.TableSizeBytes)}. {keys.map((k, i) => `${i ? 'Sort' : 'Partition'} key ${k} (${typeOf(k)})`).join(', ')}.{table.StreamSpecification && ' Changes are streamed.'}</p></div>
        <button className="primary" onClick={() => setDialog('add')}>Add item</button>
        <button onClick={() => setDialog('delete')}>Delete table</button>
      </header>
      <form className="inline" onSubmit={(e: FormEvent) => { e.preventDefault(); if (typed === partition) load(); else setPartition(typed) }}>
        {indexes.length > 0 && <select aria-label="Read from" value={index} onChange={e => setIndex(e.target.value)}><option value="">Table</option>{indexes.map(i => <option key={i.IndexName} value={i.IndexName}>Index {i.IndexName}</option>)}</select>}
        <input aria-label="Partition key value" value={typed} onChange={e => setTyped(e.target.value)} placeholder="Partition key value, or empty for all items" />
        <button>{typed ? 'Find items' : 'Refresh'}</button>
      </form>
      {error && <p className="error" role="alert">{error}</p>}
      {items.length === 0 ? <p className="hint">{partition ? 'No items have this partition key.' : 'No items yet.'}</p> : (
        <div className="scrollx"><table className="plain items"><thead><tr>{columns.map(c => <th key={c}>{c}</th>)}<th /></tr></thead><tbody>{items.map(i => (
          <tr key={JSON.stringify(keys.map(k => i[k]))}>{columns.map(c => <td key={c}><span className="cut" title={show(i[c])}>{show(i[c])}</span></td>)}
            <td><span className="inline"><button className="small" onClick={() => setDialog({ edit: i })}>Edit</button><button className="small" onClick={() => setDialog({ remove: i })}>Delete item</button></span></td></tr>
        ))}</tbody></table></div>
      )}
      {next && <div><button onClick={more}>Show more</button></div>}
      {dialog === 'add' && <Edit title="Add item" item={blank} onClose={() => setDialog('')} onSave={async i => { await api.putItem(name, i); await load() }} />}
      {typeof dialog === 'object' && 'edit' in dialog && <Edit title="Edit item" item={dialog.edit} partial={!!index} onClose={() => setDialog('')} onSave={async i => { await api.putItem(name, i); await load() }} />}
      {typeof dialog === 'object' && 'remove' in dialog && <Dialog danger title="Delete this item?" action="Delete item" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteItem(table, dialog.remove); await load() }}><p className="key">{keys.map(k => show(dialog.remove[k])).join(', ')}</p></Dialog>}
      {dialog === 'delete' && <Dialog danger title={`Delete ${name}?`} action="Delete table" onClose={() => setDialog('')} onSubmit={async () => { await api.deleteTable(name); onChange(); go('dynamodb') }}><p>Its {table.ItemCount} items are deleted too. This cannot be undone.</p></Dialog>}
    </section>
  )
}

function Edit({ title, item, partial, onClose, onSave }: { title: string; item: api.Row; partial?: boolean; onClose: () => void; onSave: (i: api.Row) => Promise<void> }) {
  const [text, setText] = useState(JSON.stringify(item, null, 2))
  return (
    <Dialog title={title} action="Save item" onClose={onClose} onSubmit={() => {
      let value
      try { value = JSON.parse(text) } catch { throw new Error('This is not valid JSON') }
      return onSave(value)
    }}>
      <label>Item<textarea autoFocus rows={14} value={text} onChange={e => setText(e.target.value)} spellCheck={false} /></label>
      <p className="hint">In DynamoDB's format: S is text, N is a number in quotes, M a map, L a list. Saving replaces the whole item.{partial && ' You are reading an index, which may not hold every attribute; switch to Table before saving.'}</p>
    </Dialog>
  )
}
