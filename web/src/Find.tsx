import { useEffect, useMemo, useRef, useState } from 'react'
import { Icon, services, type Service, type Thing } from './services'
import { go } from './ui'

type Hit = { key: string; to: string; name: string; about: string; s?: Service; words: string }
const pages: Hit[] = [
  ['', 'Home', 'Everything running here'], ['connect', 'Connect your code', 'Settings for Python, TypeScript and the CLI'], ['models', 'Models', 'Ollama or AWS Bedrock'], ['addons', 'Add-ons', 'Kafka, OpenSearch, PostgreSQL and more'],
].map(([to, name, about]) => ({ key: `/${to}`, to, name, about, words: `${name} ${about}`.toLowerCase() }))

/** Finds any service, or any bucket, queue, function and so on by name. */
export function Find({ things, onClose }: { things: Record<string, Thing[]>; onClose: () => void }) {
  const ref = useRef<HTMLDialogElement>(null)
  const [text, setText] = useState('')
  const [at, setAt] = useState(0)
  useEffect(() => ref.current?.showModal(), [])
  const all = useMemo(() => [
    ...services.map((s): Hit => ({ key: s.id, to: s.id, name: s.name, about: s.what, s, words: `${s.name} ${s.what} ${s.also}`.toLowerCase() })),
    ...pages,
    ...services.flatMap(s => (things[s.id] ?? []).map((t): Hit => ({ key: `${s.id}/${t.id}/${t.name}`, to: t.id ? `${s.id}/${encodeURIComponent(t.id)}` : s.id, name: t.name, about: `${s.name} ${s.id === 'iam' ? 'role, user or policy' : s.one}`, s, words: `${t.name} ${s.name} ${s.one}`.toLowerCase() }))),
  ], [things])
  const hits = useMemo(() => {
    const words = text.toLowerCase().split(/\s+/).filter(Boolean)
    const rank = (h: Hit) => (h.name.toLowerCase().startsWith(words[0] ?? '') ? 0 : h.name.toLowerCase().includes(words[0] ?? '') ? 1 : 2)
    return all.filter(h => words.every(w => h.words.includes(w))).sort((a, b) => (words.length ? rank(a) - rank(b) : 0)).slice(0, 50)
  }, [all, text])
  const choose = (h?: Hit) => { if (h) { onClose(); go(h.to) } }
  const move = (by: number) => {
    const next = Math.min(Math.max(at + by, 0), hits.length - 1)
    setAt(next)
    document.getElementById(`hit-${next}`)?.scrollIntoView({ block: 'nearest' })
  }
  return (
    <dialog ref={ref} className="find" aria-label="Find" onClose={onClose} onClick={e => { if (e.target === ref.current) onClose() }}>
      <input autoFocus type="search" role="combobox" aria-expanded aria-controls="hits" aria-activedescendant={hits.length ? `hit-${at}` : undefined} aria-label="Find a service or anything in it" placeholder="Find a service, bucket, queue, function…" value={text}
        onChange={e => { setText(e.target.value); setAt(0) }}
        onKeyDown={e => {
          if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); move(e.key === 'ArrowDown' ? 1 : -1) }
          else if (e.key === 'Enter') { e.preventDefault(); choose(hits[at]) }
          else if (e.key === 'Escape') { e.preventDefault(); onClose() }
        }} />
      <ul id="hits" role="listbox" aria-label="Results">{hits.map((h, i) => (
        <li key={h.key} id={`hit-${i}`} role="option" aria-selected={i === at} onMouseMove={() => setAt(i)} onClick={() => choose(h)}>
          {h.s ? <Icon s={h.s} /> : <span className="mark" />}<strong>{h.name}</strong><span className="hint">{h.about}</span></li>
      ))}</ul>
      {!hits.length && <p className="hint">Nothing here is called "{text}".</p>}
    </dialog>
  )
}
