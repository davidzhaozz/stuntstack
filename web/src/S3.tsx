import { useCallback, useEffect, useRef, useState } from 'react'
import * as api from './api'
import { Dialog, Link, go, message, size, when } from './ui'

export function S3({ bucket }: { bucket: string }) {
  const [buckets, setBuckets] = useState<api.Bucket[] | null>(null)
  const [creating, setCreating] = useState(false)
  const [name, setName] = useState('')
  const [error, setError] = useState('')
  const load = useCallback(() => api.listBuckets().then(b => { setBuckets(b); setError('') }, e => setError(message(e))), [])
  useEffect(() => { load() }, [load, bucket])

  return (
    <div className="split">
      <section className="buckets" aria-label="Buckets">
        <header>
          <h1>Buckets</h1>
          <button className="primary" onClick={() => { setName(''); setCreating(true) }}>Create bucket</button>
        </header>
        {error && <p className="error" role="alert">{error}</p>}
        {buckets?.length === 0 && <p className="hint">No buckets yet. Create one here, or from your code.</p>}
        <ul>
          {buckets?.map(b => (
            <li key={b.name}>
              <Link to={`s3/${b.name}`} aria-current={b.name === bucket ? 'page' : undefined}>
                <strong>{b.name}</strong>
                <span>{b.region}</span>
              </Link>
            </li>
          ))}
        </ul>
      </section>
      {bucket
        ? <Objects key={bucket} bucket={bucket} />
        : <section className="blank"><p>Choose a bucket to see what is in it.</p></section>}
      {creating && (
        <Dialog title="Create bucket" action="Create bucket" onClose={() => setCreating(false)}
          onSubmit={async () => { await api.createBucket(name); await load(); go(`s3/${name}`) }}>
          <label>Name<input autoFocus required value={name} onChange={e => setName(e.target.value)} placeholder="my-app-uploads" /></label>
          <p className="hint">3 to 63 characters: lowercase letters, numbers, hyphens and dots.</p>
        </Dialog>
      )}
    </div>
  )
}

type Pending = { kind: 'object'; key: string } | { kind: 'version'; key: string; id: string } | { kind: 'bucket' }

function Objects({ bucket }: { bucket: string }) {
  const [prefix, setPrefix] = useState('')
  const [list, setList] = useState<api.Listing | null>(null)
  const [versioning, setVersioning] = useState(false)
  const [selected, setSelected] = useState('')
  const [pending, setPending] = useState<Pending | null>(null)
  const [status, setStatus] = useState('')
  const [error, setError] = useState('')
  const [dropping, setDropping] = useState(false)
  const [revision, setRevision] = useState(0)
  const picker = useRef<HTMLInputElement>(null)
  const refresh = () => setRevision(r => r + 1)

  useEffect(() => {
    let current = true
    Promise.all([api.listObjects(bucket, prefix), api.getVersioning(bucket)]).then(
      ([l, v]) => { if (current) { setList(l); setVersioning(v); setError('') } },
      e => { if (current) { setList(null); setError(message(e)) } },
    )
    return () => { current = false }
  }, [bucket, prefix, revision])

  const open = (p: string) => { setPrefix(p); setSelected('') }
  const attempt = (work: Promise<unknown>) => work.then(refresh, e => setError(message(e)))
  const more = () => list && api.listObjects(bucket, prefix, list.next).then(
    n => setList({ folders: [...list.folders, ...n.folders], items: [...list.items, ...n.items], next: n.next }), e => setError(message(e)))

  async function upload(files: File[]) {
    if (!files.length) return
    try {
      for (const [i, f] of files.entries()) {
        setStatus(`Uploading ${f.name} (${i + 1} of ${files.length})`)
        await api.upload(bucket, prefix + f.name, f)
      }
      setStatus(`Uploaded ${files.length === 1 ? files[0].name : `${files.length} files`}`)
    } catch (e) { setStatus(''); setError(message(e)) }
    refresh()
  }

  const crumbs = prefix.split('/').filter(Boolean)
  const empty = list && !list.folders.length && !list.items.length

  return (
    <section className={`objects${dropping ? ' dropping' : ''}`} aria-label={`Objects in ${bucket}`}
      onDragOver={e => { e.preventDefault(); setDropping(true) }}
      onDragLeave={e => { if (!e.currentTarget.contains(e.relatedTarget as Node)) setDropping(false) }}
      onDrop={e => { e.preventDefault(); setDropping(false); upload([...e.dataTransfer.files]) }}>
      <header>
        <nav aria-label="Folder">
          <button className="crumb" onClick={() => open('')}>{bucket}</button>
          {crumbs.map((c, i) => (
            <span key={i}>/<button className="crumb" onClick={() => open(crumbs.slice(0, i + 1).join('/') + '/')}>{c}</button></span>
          ))}
        </nav>
        <label className="switch">
          <input type="checkbox" checked={versioning} disabled={!list} onChange={e => attempt(api.setVersioning(bucket, e.target.checked))} />
          Keep old versions
        </label>
        <button onClick={() => setPending({ kind: 'bucket' })}>Delete bucket</button>
        <button className="primary" onClick={() => picker.current?.click()}>Upload files</button>
        <input ref={picker} type="file" multiple hidden onChange={e => { upload([...(e.target.files ?? [])]); e.target.value = '' }} />
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      <p className="status" role="status">{status}</p>
      {empty && <p className="hint pad">{prefix ? 'This folder is empty.' : 'This bucket is empty.'} Drop files here to upload them.</p>}
      {list && !empty && (
        <div className="scroll">
          <table>
            <thead><tr><th>Name</th><th className="num">Size</th><th>Storage class</th><th>Modified</th></tr></thead>
            <tbody>
              {list.folders.map(f => (
                <tr key={f}><td colSpan={4}><button className="row folder" onClick={() => open(f)}>{f.slice(prefix.length)}</button></td></tr>
              ))}
              {list.items.map(o => (
                <tr key={o.key} className={o.key === selected ? 'selected' : ''}>
                  <td><button className="row" aria-pressed={o.key === selected} onClick={() => setSelected(o.key === selected ? '' : o.key)}>{o.key.slice(prefix.length) || o.key}</button></td>
                  <td className="num">{size(o.size)}</td><td>{o.storage}</td><td>{when(o.modified)}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {list.next && <button className="more" onClick={more}>Show more</button>}
        </div>
      )}
      {selected && <Inspector key={selected + revision} bucket={bucket} objectKey={selected} onClose={() => setSelected('')} onDelete={setPending} />}
      {pending && (
        <Dialog danger title={pending.kind === 'bucket' ? `Delete ${bucket}?` : pending.kind === 'version' ? 'Delete this version?' : 'Delete object?'}
          action={pending.kind === 'bucket' ? 'Delete bucket' : pending.kind === 'version' ? 'Delete version' : 'Delete object'}
          onClose={() => setPending(null)}
          onSubmit={async () => {
            if (pending.kind === 'bucket') { await api.deleteBucket(bucket); go('s3'); return }
            await api.remove(bucket, pending.key, pending.kind === 'version' ? pending.id : undefined)
            setSelected('')
            refresh()
          }}>
          {pending.kind === 'bucket' && <p>Only empty buckets can be deleted.</p>}
          {pending.kind !== 'bucket' && <p className="key">{pending.key}</p>}
          {pending.kind === 'object' && <p>{versioning ? 'Older versions are kept and can still be read by version ID.' : 'This cannot be undone.'}</p>}
          {pending.kind === 'version' && <p>This cannot be undone.</p>}
        </Dialog>
      )}
    </section>
  )
}

function Inspector({ bucket, objectKey, onClose, onDelete }: { bucket: string; objectKey: string; onClose: () => void; onDelete: (p: Pending) => void }) {
  const [d, setD] = useState<api.Details | null>(null)
  const [error, setError] = useState('')
  useEffect(() => { api.details(bucket, objectKey).then(setD, e => setError(message(e))) }, [bucket, objectKey])
  return (
    <aside aria-label="Object details">
      <header><h2 className="key">{objectKey}</h2><button onClick={onClose}>Close</button></header>
      <div className="actions">
        <a className="button primary" href={api.downloadUrl(bucket, objectKey)}>Download</a>
        <button onClick={() => onDelete({ kind: 'object', key: objectKey })}>Delete object</button>
      </div>
      {error && <p className="error" role="alert">{error}</p>}
      {d && <>
        <dl>{d.headers.map(([k, v]) => <div key={k}><dt>{k}</dt><dd>{v}</dd></div>)}</dl>
        {d.tags.length > 0 && <><h3>Tags</h3><dl>{d.tags.map(([k, v]) => <div key={k}><dt>{k}</dt><dd>{v}</dd></div>)}</dl></>}
        {d.versions.length > 1 && <>
          <h3>Versions</h3>
          <ul className="versions">
            {d.versions.map(v => (
              <li key={v.id}>
                <span>{when(v.modified)}{v.latest && ', current'}<small>{v.deleted ? 'Deleted' : size(v.size)}</small></span>
                {!v.deleted && <a href={api.downloadUrl(bucket, objectKey, v.id)}>Download</a>}
                <button className="small" onClick={() => onDelete({ kind: 'version', key: objectKey, id: v.id })}>Delete</button>
              </li>
            ))}
          </ul>
        </>}
      </>}
    </aside>
  )
}
