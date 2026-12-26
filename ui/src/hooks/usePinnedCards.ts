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
  const currentPins = useRef(pins)
  useLayoutEffect(() => { currentPins.current = pins }, [pins])

  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key === key || event.key === null) setPins(readPins(key))
    }
    window.addEventListener('storage', sync)
    return () => window.removeEventListener('storage', sync)
  }, [key])

  const togglePin = useCallback((id: number) => {
    const rows = Array.from(listRef.current!.querySelectorAll<HTMLElement>(':scope > [data-pin-id]'))
    const active = document.activeElement
    const focused = active instanceof HTMLElement && active.matches(':focus-visible')
      && active.closest<HTMLElement>('[data-pin-id]')?.dataset.pinId === String(id) ? active : null
    const animate = !window.matchMedia('(prefers-reduced-motion: reduce)').matches
    const previous = animate ? rows.map(row => row.getBoundingClientRect()) : []
    for (const row of rows) row.getAnimations().forEach(animation => animation.cancel())

    const next = new Set(currentPins.current)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    flushSync(() => setPins(next))
    try { localStorage.setItem(key, JSON.stringify([...next])) } catch { /* 当前页面仍可置顶。 */ }

    // 键盘置顶后焦点跟随按钮。跨视口时跳过长距离位移动画，鼠标仍留在原阅读位置。
    if (focused?.isConnected) {
      const viewport = listRef.current?.closest('main')?.getBoundingClientRect()
      const box = focused.getBoundingClientRect()
      if (viewport && (box.top < viewport.top + 2 || box.bottom > viewport.bottom - 2)) {
        focused.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' })
        return
      }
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
