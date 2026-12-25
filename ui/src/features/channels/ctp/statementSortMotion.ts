import { flushSync } from 'react-dom'

function visibleRows(body: HTMLTableSectionElement, height: number) {
  const positions = new Map<HTMLTableRowElement, number>()
  for (const row of body.rows) {
    if (row.offsetTop >= height) break
    positions.set(row, row.offsetTop)
  }
  return positions
}

/** 只覆盖原来可见的明细，沿用真实列宽，不复制整份结算单或让副本参与布局。 */
function crossfade(panel: HTMLElement, table: HTMLTableElement, before: Map<HTMLTableRowElement, number>) {
  const overlay = table.cloneNode(false) as HTMLTableElement
  overlay.inert = true
  overlay.classList.add('pointer-events-none', 'absolute', 'left-0', 'table-fixed', 'bg-popover')
  overlay.style.top = `${table.tBodies[0].offsetTop}px`
  overlay.style.width = `${table.getBoundingClientRect().width}px`
  const columns = document.createElement('colgroup')
  for (const cell of table.rows[0].cells) {
    const col = document.createElement('col')
    col.style.width = `${cell.getBoundingClientRect().width}px`
    columns.append(col)
  }
  overlay.append(columns)
  const body = overlay.createTBody()
  for (const row of before.keys()) body.append(row.cloneNode(true))
  panel.append(overlay)
  const fade = overlay.animate([{ opacity: 1 }, { opacity: 0 }], { duration: 180, easing: 'cubic-bezier(.4,0,.2,1)' })
  fade.onfinish = () => overlay.remove()
  return () => { fade.cancel(); overlay.remove() }
}

/** 小范围交换沿纵轴滑移；跨出视口或穿越多行时，改为整块交接。 */
export function animateStatementSort(panel: HTMLDivElement, update: () => void) {
  panel.scrollTop = 0
  const table = panel.querySelector('table')!
  const body = table.tBodies[0]
  if (!body.rows.length || window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
    update()
    return
  }
  const before = visibleRows(body, panel.clientHeight)
  flushSync(update)
  const after = visibleRows(body, panel.clientHeight)
  const moves = []
  for (const [row, top] of after) {
    const previous = before.get(row)
    if (previous == null || Math.abs(previous - top) > row.offsetHeight * 2) return crossfade(panel, table, before)
    if (previous !== top) moves.push({ row, delta: previous - top })
  }
  const animations = moves.map(({ row, delta }) => row.animate(
    [{ transform: `translateY(${delta}px)` }, { transform: 'translateY(0)' }],
    { duration: 240, easing: 'cubic-bezier(.32,.72,0,1)' },
  ))
  return () => animations.forEach(animation => animation.cancel())
}
