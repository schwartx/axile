import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { flushSync } from 'react-dom'

function readPins(key: string): Set<number> {
  try {
    const ids: unknown = JSON.parse(localStorage.getItem(key) ?? '[]')
    return new Set(Array.isArray(ids) ? ids.filter(Number.isSafeInteger) : [])
  } catch { return new Set() }
}

export function usePinnedCards(key: 'axile-pinned-accounts' | 'axile-pinned-portfolios') {
  const [pins, setPins] = useState(() => readPins(key))
  const listRef = useRef<HTMLDivElement>(null)
  const current = useRef(pins)
  useLayoutEffect(() => { current.current = pins }, [pins])

  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key === key || event.key === null) setPins(readPins(key))
    }
    window.addEventListener('storage', sync)
    return () => window.removeEventListener('storage', sync)
  }, [key])

  const togglePin = useCallback((id: number) => {
    const rows = Array.from(listRef.current!.querySelectorAll<HTMLElement>(':scope > [data-pin-id]'))
    const focused = document.activeElement
    const keyboard = focused instanceof HTMLElement && focused.matches(':focus-visible')
      && listRef.current!.contains(focused) && focused.closest<HTMLElement>('[data-pin-id]')?.dataset.pinId === String(id)
    const animate = !keyboard && !window.matchMedia('(prefers-reduced-motion: reduce)').matches
    const previous = animate ? rows.map(row => row.getBoundingClientRect()) : []
    for (const row of rows) row.getAnimations().forEach(animation => animation.cancel())

    const next = new Set(current.current)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    flushSync(() => setPins(next))
    try { localStorage.setItem(key, JSON.stringify([...next])) } catch { /* 当前页面仍可置顶。 */ }

    if (keyboard) {
      // 重排可能卸下再挂回按钮。键盘操作跟随焦点，鼠标操作保持原滚动位置。
      focused.focus({ preventScroll: true })
      const viewport = focused.closest('main')?.getBoundingClientRect()
      const rect = focused.getBoundingClientRect()
      if (viewport && (rect.top < viewport.top + 4 || rect.bottom > viewport.bottom - 4)) {
        focused.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' })
      }
      return
    }
    if (!animate) return
    const positions = rows.map(row => row.getBoundingClientRect())
    rows.forEach((row, index) => {
      const dx = previous[index].left - positions[index].left
      const dy = previous[index].top - positions[index].top
      if (!dx && !dy) return
      const zIndex = row.dataset.pinId === String(id) ? '1' : '0'
      row.animate([{ transform: `translate(${dx}px, ${dy}px)`, zIndex }, { transform: 'translate(0, 0)', zIndex }],
        { duration: 240, easing: 'cubic-bezier(.2,.7,.2,1)' })
    })
  }, [key])

  return { pins, listRef, togglePin }
}
