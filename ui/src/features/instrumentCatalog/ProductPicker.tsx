import { Search, X } from 'lucide-react'
import { useId, useLayoutEffect, useRef, useState } from 'react'
import { isCompositionKey } from '@/lib/keyboard'
import { matchingProducts, moveProductHighlight } from '@/features/instrumentCatalog/productSuggestions'
import type { Product } from '@/features/instrumentCatalog/catalogApi'

export const inputStyle = 'min-h-9 min-w-0 rounded-[9px] border border-line bg-fill px-3 py-2 text-[13px] text-ink-1 outline-none focus:border-accent'

export function ProductOptions({ id, query, matches, active, pick, compact = false }: {
  id: string; query: string; matches: Product[]; active: number; pick: (code: string) => void; compact?: boolean
}) {
  const list = useRef<HTMLUListElement>(null)
  const highlighted = matches[active]?.code
  // 键盘高亮、重新聚焦和替换查询都要在新列表挂载后滚动。
  useLayoutEffect(() => {
    if (!list.current) return
    if (active <= 0) list.current.scrollTop = 0
    else list.current.children[active]?.scrollIntoView({ block: 'nearest', behavior: 'instant' })
  }, [active, highlighted, query])
  return matches.length ? <ul ref={list} tabIndex={-1} id={`${id}-options`} role="listbox" aria-label="品种联想" className={compact ? 'max-h-42 overflow-auto' : 'max-h-28 overflow-auto'}>
    {matches.map(({ code, name }, index) => <li key={code} id={`${id}-${code}`} role="option"
      aria-selected={active === index} onMouseDown={event => event.preventDefault()} onClick={() => pick(code)}
      className={`flex cursor-pointer items-center justify-between rounded px-2 text-[13px] hover:bg-fill aria-selected:bg-fill ${compact ? 'min-h-7 gap-2' : 'gap-3 py-1.5'}`}>
      <span>{name}</span><span className="font-mono text-ink-2">{code}</span>
    </li>)}
  </ul> : <p role="status" className="px-2 py-1.5 text-[12px] text-ink-2">没有可选的匹配品种</p>
}

export function ProductPicker({ products, selected, onChange, disabled }: {
  products: Product[]; selected: string[]; onChange: (codes: string[]) => void; disabled: boolean
}) {
  const id = useId()
  const input = useRef<HTMLInputElement>(null)
  const [query, setQuery] = useState('')
  const [focused, setFocused] = useState(false)
  const [active, setActive] = useState(0)
  const term = query.trim().toLowerCase()
  const matches = matchingProducts(products, selected, query)
  const suggestionOpen = focused && !!term && !disabled
  const expanded = suggestionOpen && matches.length > 0
  const pick = (code: string) => {
    onChange([...selected, code])
    setQuery('')
    setActive(0)
  }
  return <div className="relative w-full" onBlur={event => {
      if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false)
    }}>
      <label htmlFor={id} className="sr-only">搜索要下载的品种</label>
      <div className={`${inputStyle} flex flex-wrap items-center gap-1.5 py-1.5 focus-within:border-accent`}>
        <Search size={15} aria-hidden className="shrink-0 text-ink-3" />
        {selected.map(code => <span key={code} className="inline-flex items-center gap-1 rounded bg-surface px-1.5 text-[12px]">
          <span className="font-mono">{code}</span>
          <button type="button" disabled={disabled} aria-label={`移除 ${code}`} className="cursor-pointer p-0.5 hover:text-ink-1 focus-visible:outline-accent"
            onClick={() => {
              onChange(selected.filter(item => item !== code))
              window.requestAnimationFrame(() => input.current?.focus())
            }}><X size={13} aria-hidden /></button>
        </span>)}
        <input ref={input} id={id} role="combobox" aria-autocomplete="list" aria-expanded={expanded}
          aria-controls={expanded ? `${id}-options` : undefined}
          aria-activedescendant={expanded ? `${id}-${matches[active]?.code}` : undefined}
          className="min-w-20 flex-1 bg-transparent outline-none" value={query} disabled={disabled || selected.length >= 8}
          placeholder={selected.length >= 8 ? '最多 8 个品种' : selected.length ? '添加品种' : '搜索要下载的品种，如 rb、白银'} autoComplete="off"
          onFocus={() => setFocused(true)} onClick={() => setFocused(true)}
          onChange={event => { setQuery(event.target.value); setActive(0); setFocused(true) }}
          onKeyDown={event => {
            if (isCompositionKey(event.nativeEvent) || !term) return
            if (!suggestionOpen) {
              if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
                event.preventDefault()
                setActive(event.key === 'ArrowUp' && matches.length ? matches.length - 1 : 0)
                setFocused(true)
              }
              return
            }
            if (event.key === 'Escape') {
              event.preventDefault(); event.stopPropagation(); setFocused(false)
            } else if (moveProductHighlight(event, matches, active, setActive)) return
            else if (event.key === 'Enter') {
              event.preventDefault()
              if (matches[active]) pick(matches[active].code)
            }
          }} />
      </div>
      {suggestionOpen && <div
        className="absolute inset-x-0 top-full z-10 mt-1 rounded-lg border border-line bg-popover p-1 shadow-md">
        <ProductOptions id={id} query={query} matches={matches} active={active} pick={pick} />
      </div>}
    </div>
}
