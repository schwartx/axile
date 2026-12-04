import type { KeyboardEvent } from 'react'
import type { Product } from './catalogApi'

export function matchingProducts(products: Product[], selected: string[], query: string) {
  const term = query.trim().toLowerCase()
  if (!term) return []
  return products.filter(({ code, name }) =>
    !selected.includes(code) && (code.toLowerCase().startsWith(term) || name.includes(term))).slice(0, 8)
}

export function moveProductHighlight(event: KeyboardEvent<HTMLInputElement>, id: string, matches: Product[], active: number, setActive: (index: number) => void) {
  if (!matches.length || (event.key !== 'ArrowDown' && event.key !== 'ArrowUp')) return false
  event.preventDefault()
  const step = event.key === 'ArrowDown' ? 1 : -1
  const index = active < 0 && step < 0 ? matches.length - 1 : (active + step + matches.length) % matches.length
  setActive(index)
  document.getElementById(`${id}-${matches[index].code}`)?.scrollIntoView({ block: 'nearest' })
  return true
}
