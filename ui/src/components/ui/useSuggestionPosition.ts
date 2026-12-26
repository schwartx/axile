import { useLayoutEffect, type RefObject } from 'react'

export function useSuggestionPosition(input: RefObject<HTMLElement | null>, panel: RefObject<HTMLElement | null>, minWidth = 0, maxHeight = 192) {
  useLayoutEffect(() => {
    const anchor = input.current
    const popup = panel.current
    if (!anchor || !popup) return
    const place = () => {
      const { left, top, bottom, width } = anchor.getBoundingClientRect()
      const gap = 6
      const margin = 8
      const below = window.innerHeight - bottom - gap - margin
      const popupWidth = Math.min(Math.max(width, minWidth), window.innerWidth - margin * 2)
      const above = top - gap - margin
      const flip = below < Math.min(maxHeight, popup.scrollHeight) && above > below
      Object.assign(popup.style, {
        left: `${Math.min(left, window.innerWidth - margin - popupWidth)}px`,
        width: `${popupWidth}px`,
        top: flip ? 'auto' : `${bottom + gap}px`,
        bottom: flip ? `${window.innerHeight - top + gap}px` : 'auto',
        maxHeight: `${Math.min(maxHeight, flip ? above : below)}px`,
      })
    }
    place()
    // 方向键和查询按钮都能改变高亮。只在挂载、重排或高度变化后显示当前项，
    // 观察真正限高的外层，普通滚轮滚动不干预。
    const activeId = anchor.getAttribute('aria-activedescendant')
    const active = activeId ? document.getElementById(activeId) : null
    let observer: ResizeObserver | undefined
    if (active && popup.contains(active)) {
      const reveal = () => active.scrollIntoView({ block: 'nearest', behavior: 'instant' })
      reveal()
      observer = new ResizeObserver(reveal)
      observer.observe(popup)
    }
    window.addEventListener('resize', place)
    window.addEventListener('scroll', place, true)
    return () => {
      observer?.disconnect()
      window.removeEventListener('resize', place)
      window.removeEventListener('scroll', place, true)
    }
  })
}
