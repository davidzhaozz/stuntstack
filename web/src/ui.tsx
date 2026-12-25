import { Fragment, useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react'

export function size(n: number) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let i = 0
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++ }
  return `${i && n < 10 ? n.toFixed(1) : Math.round(n)} ${units[i]}`
}
export const when = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })
export const message = (e: unknown) => (e instanceof TypeError ? 'The emulator is not answering. Is it still running?' : (e as Error).message)

export function go(path: string) {
  history.pushState(null, '', `/_console/${path}`)
  dispatchEvent(new PopStateEvent('popstate'))
}
export function Link({ to, children, ...rest }: { to: string; children: ReactNode; className?: string; 'aria-current'?: 'page' }) {
  return (
    <a href={`/_console/${to}`} {...rest} onClick={e => {
      if (e.metaKey || e.ctrlKey || e.shiftKey) return
      e.preventDefault()
      go(to)
    }}>{children}</a>
  )
}

export function Dialog({ title, action, danger, onClose, onSubmit, children }: {
  title: string; action: string; danger?: boolean; onClose: () => void; onSubmit: () => Promise<unknown>; children: ReactNode
}) {
  const ref = useRef<HTMLDialogElement>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  useEffect(() => ref.current?.showModal(), [])
  const submit = async (e: FormEvent) => {
    e.preventDefault()
    setBusy(true)
    setError('')
    try { await onSubmit(); onClose() } catch (e) { setError(message(e)); setBusy(false) }
  }
  return (
    <dialog ref={ref} onClose={onClose} aria-label={title}>
      <form onSubmit={submit}>
        <h2>{title}</h2>
        {children}
        {error && <p className="error" role="alert">{error}</p>}
        <footer>
          <button type="button" onClick={onClose}>Cancel</button>
          <button className={danger ? 'danger' : 'primary'} disabled={busy}>{action}</button>
        </footer>
      </form>
    </dialog>
  )
}

export function Copy({ text }: { text: string }) {
  const [done, setDone] = useState(false)
  return (
    <button className="small" onClick={async () => { await navigator.clipboard.writeText(text); setDone(true); setTimeout(() => setDone(false), 1500) }}>
      {done ? 'Copied' : 'Copy'}
    </button>
  )
}

/** Runs now and then every two seconds, for pages that follow what your code does. */
export function usePoll(load: () => void) {
  useEffect(() => { load(); const t = setInterval(load, 2000); return () => clearInterval(t) }, [load])
}
export const lastPart = (arn: string) => arn.split(/[:/]/).pop()!

export function Deliveries({ list }: { list: { to: string; by: string | null; error: string | null }[] }) {
  if (!list.length) return <span className="hint">Nobody: nothing matched</span>
  return <ul className="deliveries">{list.map((d, i) => (
    <li key={i}>{d.to.startsWith('arn:') ? `${d.to.split(':')[2]} ${lastPart(d.to)}` : d.to}{d.by && <span className="hint"> by rule {d.by}</span>}{d.error && <span className="error"> failed: {d.error}</span>}</li>
  ))}</ul>
}

/** The usual page: a list to choose from, and the chosen thing beside it. */
export function Browse<T>({ title, path, list, idOf, label, note, chosen, create, onCreate, empty, choose, children }: {
  title: string; path: string; list: () => Promise<T[]>; idOf: (t: T) => string; label: (t: T) => string; note?: (t: T) => string; chosen: string
  create?: string; onCreate?: (close: () => void, reload: () => void) => ReactNode; empty: string; choose: string; children: (t: T, reload: () => void) => ReactNode
}) {
  const [items, setItems] = useState<T[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const latest = useRef(list)
  const load = useCallback(() => { latest.current().then(i => { setItems(i); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  const item = items?.find(i => idOf(i) === chosen)
  return (
    <div className="split">
      <section className="buckets" aria-label={title}>
        <header><h1>{title}</h1>{create && <button className="primary" onClick={() => setCreating(true)}>{create}</button>}</header>
        {error && <p className="error" role="alert">{error}</p>}
        {items?.length === 0 && <p className="hint">{empty}</p>}
        <ul>{items?.map(i => (
          <li key={idOf(i)}><Link to={`${path}/${encodeURIComponent(idOf(i))}`} aria-current={i === item ? 'page' : undefined}><strong>{label(i)}</strong>{note && <span>{note(i)}</span>}</Link></li>
        ))}</ul>
      </section>
      {item ? <Fragment key={chosen}>{children(item, load)}</Fragment> : <section className="blank"><p>{chosen && items ? 'This no longer exists.' : choose}</p></section>}
      {creating && onCreate?.(() => setCreating(false), load)}
    </div>
  )
}
export const open = (path: string, id: string) => go(`${path}/${encodeURIComponent(id)}`)
export const day = (seconds: number) => when(new Date(seconds * 1000).toISOString())
