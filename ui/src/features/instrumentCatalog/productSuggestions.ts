import type { KeyboardEvent } from 'react'
import type { Product } from '@/features/instrumentCatalog/catalogApi'

export function catalogProductKey(products: Product[], input: string) {
  const term = input.toLowerCase()
  const matches = products.filter(p => p.code.toLowerCase() === term || p.key?.toLowerCase() === term)
  return matches.length === 1 ? matches[0].key : undefined
}

export function matchingProducts(products: Product[], selected: string[], query: string) {
  const term = query.trim().toLowerCase()
  if (!term) return []
  return products.filter(({ code, name }) =>
    !selected.includes(code) && (code.toLowerCase().startsWith(term) || name.includes(term))).slice(0, 8)
}

export function moveProductHighlight(event: KeyboardEvent<HTMLInputElement>, matches: Product[], active: number, setActive: (index: number) => void) {
  if (!matches.length || (event.key !== 'ArrowDown' && event.key !== 'ArrowUp')) return false
  event.preventDefault()
  const step = event.key === 'ArrowDown' ? 1 : -1
  const index = active < 0 && step < 0 ? matches.length - 1 : (active + step + matches.length) % matches.length
  setActive(index)
  return true
}
