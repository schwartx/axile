import { useLayoutEffect, type RefObject } from 'react'

export function useSuggestionPosition(input: RefObject<HTMLInputElement | null>, panel: RefObject<HTMLElement | null>, minWidth = 0) {
  useLayoutEffect(() => {
    const anchor = input.current
    const popup = panel.current
    if (!anchor || !popup) return
    const place = () => {
      const { left, top, bottom, width } = anchor.getBoundingClientRect()
      const gap = 6
      const margin = 8
      const maxHeight = 192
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
    window.addEventListener('resize', place)
    window.addEventListener('scroll', place, true)
    return () => {
      window.removeEventListener('resize', place)
      window.removeEventListener('scroll', place, true)
    }
  })
}
