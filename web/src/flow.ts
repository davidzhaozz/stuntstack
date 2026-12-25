// Places the states of a workflow on a drawing: rows from top to bottom, with branches inside their state.

export type State = { Type: string; Next?: string; End?: boolean; Default?: string; Choices?: { Next: string }[]; Catch?: { Next: string }[]; Branches?: Flow[]; ItemProcessor?: Flow; Iterator?: Flow; Resource?: string }
export type Flow = { StartAt: string; States: Record<string, State> }
export type Box = { name: string; type: string; x: number; y: number; w: number; h: number; outer: boolean }
export type Line = { path: string; caught: boolean }
export type Drawing = { boxes: Box[]; lines: Line[]; w: number; h: number }

const WIDE = 172, HIGH = 46, GAP = 26, ROW = 44, EDGE = 14, TITLE = 26
type Item = { id: string; state?: string; w: number; h: number; x: number; inside?: Drawing[] }

export function draw(flow: Flow): Drawing {
  const states = flow.States
  const exits = (name: string) => {
    const s = states[name]
    const all = [...(s.Choices ?? []).map(c => ({ to: c.Next, caught: false })), { to: s.Default, caught: false }, { to: s.Next, caught: false }, ...(s.Catch ?? []).map(c => ({ to: c.Next, caught: true }))]
    return all.filter((e, i): e is { to: string; caught: boolean } => !!e.to && !!states[e.to] && all.findIndex(o => o.to === e.to) === i)
  }
  // Walk from the start. A line to a state that is still open goes back up.
  const open = new Set<string>(), order: string[] = [], back = new Set<string>()
  const visit = (name: string) => {
    open.add(name)
    for (const { to } of exits(name)) {
      if (open.has(to)) back.add(`${name}\n${to}`)
      else if (!order.includes(to)) visit(to)
    }
    open.delete(name)
    order.unshift(name)
  }
  if (states[flow.StartAt]) visit(flow.StartAt)
  for (const name of Object.keys(states)) if (!order.includes(name)) order.push(name)
  const row: Record<string, number> = Object.fromEntries(order.map(n => [n, 0]))
  for (const name of order) for (const { to } of exits(name)) if (!back.has(`${name}\n${to}`)) row[to] = Math.max(row[to], row[name] + 1)

  const rows: Item[][] = []
  const add = (r: number, i: Item) => { (rows[r] ??= []).push(i); return i }
  const items: Record<string, Item> = {}
  for (const name of order) {
    const s = states[name]
    const inner = s.Branches ?? [s.ItemProcessor ?? s.Iterator].filter((f): f is Flow => !!f)
    const inside = inner.map(draw)
    const w = inside.length ? Math.max(WIDE, inside.reduce((n, d) => n + d.w + GAP, -GAP) + 2 * EDGE) : WIDE
    const h = inside.length ? Math.max(...inside.map(d => d.h)) + TITLE + EDGE : HIGH
    items[name] = add(row[name], { id: name, state: name, w, h, x: 0, inside: inside.length ? inside : undefined })
  }
  // Lines that pass a row get a narrow place of their own there, so they do not cross a box.
  const links: { stops: Item[]; caught: boolean }[] = [], loops: { from: Item; to: Item; caught: boolean }[] = []
  for (const name of order) for (const { to, caught } of exits(name)) {
    if (back.has(`${name}\n${to}`)) { loops.push({ from: items[name], to: items[to], caught }); continue }
    const stops = [items[name]]
    for (let r = row[name] + 1; r < row[to]; r++) stops.push(add(r, { id: `${name}>${to}@${r}`, w: 8, h: 0, x: 0 }))
    links.push({ stops: [...stops, items[to]], caught })
  }
  // Put each item near what leads to it.
  const above = new Map<Item, Item[]>()
  for (const { stops } of links) stops.slice(1).forEach((s, i) => above.set(s, [...(above.get(s) ?? []), stops[i]]))
  const middle = (i: Item) => i.x + i.w / 2
  const wide = Math.max(...rows.map(r => r.reduce((n, i) => n + i.w + GAP, -GAP)))
  for (const r of rows) {
    const want = new Map(r.map(i => [i, (above.get(i) ?? []).reduce((n, a, _, all) => n + middle(a) / all.length, 0)]))
    r.sort((a, b) => want.get(a)! - want.get(b)!)
    let x = (wide - r.reduce((n, i) => n + i.w + GAP, -GAP)) / 2
    for (const i of r) { i.x = x; x += i.w + GAP }
  }
  const top: number[] = [], tall = rows.map(r => Math.max(...r.map(i => i.h)))
  rows.forEach((_, i) => { top[i] = i ? top[i - 1] + tall[i - 1] + ROW : 0 })
  const rowOf = new Map(rows.flatMap((r, n) => r.map(i => [i, n] as const)))
  const y = (i: Item) => top[rowOf.get(i)!]

  const boxes: Box[] = [], lines: Line[] = []
  for (const i of rows.flat()) if (i.state) {
    boxes.push({ name: i.state, type: states[i.state].Type, x: i.x, y: y(i), w: i.w, h: i.h, outer: !!i.inside })
    let x = i.x + EDGE
    for (const d of i.inside ?? []) {
      const shift = (p: string) => p.replace(/(-?[\d.]+),(-?[\d.]+)/g, (_, a, b) => `${Number(a) + x},${Number(b) + y(i) + TITLE}`)
      boxes.push(...d.boxes.map(b => ({ ...b, x: b.x + x, y: b.y + y(i) + TITLE })))
      lines.push(...d.lines.map(l => ({ ...l, path: shift(l.path) })))
      x += d.w + GAP
    }
  }
  for (const { stops, caught } of links) {
    let path = ''
    stops.forEach((s, n) => {
      if (!n) { path = `M${middle(s)},${y(s) + s.h}`; return }
      const before = stops[n - 1], from = y(before) + before.h, to = y(s) - (s.state ? 5 : 0), bend = (to - from) / 2
      path += ` C${middle(before)},${from + bend} ${middle(s)},${to - bend} ${middle(s)},${to}`
      if (!s.state) path += ` L${middle(s)},${y(s) + tall[rowOf.get(s)!]}`
      if (!s.state) s.h = tall[rowOf.get(s)!]
    })
    lines.push({ path, caught })
  }
  let right = wide
  for (const { from, to, caught } of loops) {
    right += 18
    const a = y(from) + from.h / 2, b = y(to) + to.h / 2
    lines.push({ caught, path: `M${from.x + from.w},${a} C${right},${a} ${right},${a} ${right},${a + (b < a ? -14 : 14)} L${right},${b + (b < a ? 14 : -14)} C${right},${b} ${right},${b} ${to.x + to.w + 5},${b}` })
  }
  return { boxes, lines, w: right, h: top[top.length - 1] + tall[tall.length - 1] }
}
