import { Icon, service } from './services'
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

/** Text that is probably JSON, tidied and coloured. */
export function Code({ text, ...rest }: { text: string; 'aria-label'?: string }) {
  let shown = text
  try { shown = JSON.stringify(JSON.parse(text), null, 2) } catch { return <pre {...rest}>{text}</pre> }
  const parts = shown.split(/("(?:[^"\\]|\\.)*"(?:\s*:)?|\b(?:true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/)
  return <pre {...rest}>{parts.map((p, i) => (i % 2 ? <span key={i} className={p.endsWith(':') ? 'j-key' : p.startsWith('"') ? 'j-text' : 'j-value'}>{p}</span> : p))}</pre>
}

/** An address or ARN under a title, ready to copy. */
export function Arn({ text }: { text: string }) {
  const [done, setDone] = useState(false)
  return (
    <p className="arn"><code title={text}>{text}</code>
      <button type="button" className="link" aria-label={text.startsWith('arn:') ? 'Copy ARN' : 'Copy address'} onClick={async () => { await navigator.clipboard.writeText(text); setDone(true); setTimeout(() => setDone(false), 1500) }}>{done ? 'Copied' : 'Copy'}</button></p>
  )
}

/** Remembers a small choice between visits. */
export function useKept(key: string, first: string): [string, (v: string) => void] {
  const [value, setValue] = useState(() => { try { return localStorage.getItem(key) ?? first } catch { return first } })
  return [value, v => { setValue(v); try { localStorage.setItem(key, v) } catch { /* Private windows may refuse. */ } }]
}

/** The same code in each language, with the last chosen language in front. */
export function Snippet({ code }: { code: Record<string, string> }) {
  const [kept, setLanguage] = useKept('language', 'Python')
  const language = code[kept] ? kept : Object.keys(code)[0]
  return (
    <div className="snippet">
      <header><div className="tabs" role="group" aria-label="Language">{Object.keys(code).map(l => <button type="button" key={l} aria-pressed={l === language} onClick={() => setLanguage(l)}>{l}</button>)}</div><Copy text={code[language]} /></header>
      <pre>{code[language]}</pre>
    </div>
  )
}

/** The usual page: a list to choose from, and the chosen thing beside it. The first is shown until you choose. */
export function Browse<T>({ title, path, list, idOf, label, note, chosen, create, onCreate, empty, children }: {
  title: string; path: string; list: () => Promise<T[]>; idOf: (t: T) => string; label: (t: T) => string; note?: (t: T) => string; chosen: string
  create?: string; onCreate?: (close: () => void, reload: () => void, items: T[]) => ReactNode; empty: string; children: (t: T, reload: () => void, items: T[]) => ReactNode
}) {
  const [items, setItems] = useState<T[] | null>(null)
  const [error, setError] = useState('')
  const [creating, setCreating] = useState(false)
  const [filter, setFilter] = useState('')
  const latest = useRef(list)
  const seen = useRef('')
  const load = useCallback(() => { latest.current().then(i => { setItems(i); setError('') }, e => setError(message(e))) }, [])
  usePoll(load)
  const item = chosen ? items?.find(i => idOf(i) === chosen) : items?.[0]
  // After deleting the one on screen, go on with the others.
  useEffect(() => {
    if (item) seen.current = chosen
    else if (items && chosen && seen.current === chosen) go(path)
  }, [item, items, chosen, path])
  const s = service(path)!
  const shown = items?.filter(i => label(i).toLowerCase().includes(filter.trim().toLowerCase()))
  const button = create && <button className="primary" onClick={() => setCreating(true)}>{create}</button>
  const dialog = creating && onCreate?.(() => setCreating(false), load, items ?? [])
  if (items?.length === 0) return (
    <div className="page empty">
      <header className="title"><Icon s={s} big /><div><h1>{s.name}</h1><p className="hint">{s.what}</p></div></header>
      {error && <p className="error" role="alert">{error}</p>}
      <p className="lede">{empty}</p>
      {button && <div>{button}</div>}
      {s.python && s.typescript && <><h2>{button ? 'Or from your code' : 'From your code'}</h2><Snippet code={{ Python: s.python, TypeScript: s.typescript }} /><p className="hint">It appears here by itself. <Link to="connect">Connect your code first</Link></p></>}
      {dialog}
    </div>
  )
  return (
    <div className="split">
      <section className="buckets" aria-label={title}>
        <header><Icon s={s} /><div><h1>{title}</h1><p className="hint">{s.name}</p></div>{button}</header>
        {error && <p className="error" role="alert">{error}</p>}
        {items && items.length > 7 && <input type="search" className="narrow" aria-label={`Find in ${title.toLowerCase()}`} placeholder={`Find in ${items.length}`} value={filter} onChange={e => setFilter(e.target.value)} />}
        <ul>{shown?.map(i => (
          <li key={idOf(i)}><Link to={`${path}/${encodeURIComponent(idOf(i))}`} aria-current={i === item ? 'page' : undefined}><strong>{label(i)}</strong>{note && <span>{note(i)}</span>}</Link></li>
        ))}</ul>
        {shown?.length === 0 && <p className="hint">No name contains "{filter}".</p>}
      </section>
      {item ? <Fragment key={idOf(item)}>{children(item, load, items!)}</Fragment> : <section className="blank">{items && <p>This no longer exists. <Link to={path}>Show the others</Link></p>}</section>}
      {dialog}
    </div>
  )
}
export const open = (path: string, id: string) => go(`${path}/${encodeURIComponent(id)}`)
export const day = (seconds: number) => when(new Date(seconds * 1000).toISOString())
