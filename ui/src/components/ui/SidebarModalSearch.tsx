import { Search } from 'lucide-react'
import { useId, useRef, useState, type ReactNode } from 'react'

type SearchSection<Key extends string> = { id: Key; label: string; icon: ReactNode; searchLabel?: string; searchItems?: readonly string[] }

function highlight(label: string, query: string) {
  const parts: ReactNode[] = []
  let start = 0
  const lower = label.toLowerCase()
  for (let i = lower.indexOf(query); i !== -1; i = lower.indexOf(query, start)) {
    parts.push(label.slice(start, i), <mark key={i} className="bg-transparent text-accent">{label.slice(i, i + query.length)}</mark>)
    start = i + query.length
  }
  return [...parts, label.slice(start)]
}

export function SidebarModalSearch<Key extends string>({ sections, onChoose }: {
  sections: readonly SearchSection<Key>[]
  onChoose: (section: Key, item?: string) => void
}) {
  const [text, setText] = useState('')
  const [focused, setFocused] = useState(false)
  const [index, setIndex] = useState(0)
  const list = useRef<HTMLUListElement>(null)
  const listId = useId()
  const query = text.trim().toLowerCase()
  const open = focused && Boolean(query)
  const results = open ? sections.flatMap(section =>
    [undefined, ...(section.searchItems ?? [])]
      .map(item => ({ section, item, label: section.label.toLowerCase().includes(query) ? section.label : section.searchLabel ?? section.label }))
      .filter(({ item, label }) => (item ?? label).toLowerCase().includes(query)),
  ) : []

  function choose(i: number) {
    const result = results[i]
    if (!result) return
    setText('')
    setIndex(0)
    onChoose(result.section.id, result.item)
  }

  return <div className="relative mb-2 md:mb-3">
    <Search size={15} aria-hidden className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-ink-3" />
    <input type="text" role="combobox" aria-label="搜索设置" aria-autocomplete="list" aria-expanded={open}
      aria-controls={open ? listId : undefined} aria-activedescendant={open && results.length ? listId + index : undefined}
      autoComplete="off" placeholder="搜索设置" value={text}
      className="h-8 w-full rounded-lg bg-field pr-2 pl-8 text-sm text-ink-1 placeholder:text-ink-3 focus-visible:outline-2 focus-visible:outline-accent"
      onFocus={() => setFocused(true)} onBlur={() => setFocused(false)}
      onChange={e => { setText(e.target.value); setIndex(0); if (list.current) list.current.scrollTop = 0 }}
      onKeyDown={e => {
        if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) { e.stopPropagation(); return }
        if (!open) return
        if (e.key === 'Escape') { e.preventDefault(); setText(''); setIndex(0); return }
        if (e.key === 'Enter') { e.preventDefault(); choose(index); return }
        if (!results.length || (e.key !== 'ArrowDown' && e.key !== 'ArrowUp')) return
        e.preventDefault()
        const next = (index + (e.key === 'ArrowDown' ? 1 : -1) + results.length) % results.length
        setIndex(next)
        list.current?.children[next]?.scrollIntoView({ block: 'nearest' })
      }} />
    {open && <div className="absolute top-full left-0 z-10 mt-1 w-72 max-md:max-w-full rounded-xl border border-line bg-popover p-1 shadow-popover">
      <ul id={listId} role="listbox" aria-label="搜索结果" ref={list} className="max-h-[min(20rem,45dvh)] overflow-y-auto overscroll-contain">
        {results.map(({ section, item, label }, i) => <li key={section.id + '/' + (item ?? '')} id={listId + i}
          role="option" aria-selected={index === i} onPointerMove={() => setIndex(i)}
          onMouseDown={e => e.preventDefault()} onClick={() => choose(i)}
          className="flex cursor-pointer items-start gap-2.5 rounded-lg px-2 py-1.5 text-sm text-ink-1 aria-selected:bg-option-hover">
          <span className="mt-0.5 shrink-0">{section.icon}</span>
          <span>{highlight(label, query)}{item && <span className="block text-[13px] text-ink-3">{highlight(item, query)}</span>}</span>
        </li>)}
      </ul>
      {!results.length && <p role="status" className="px-2 py-2 text-sm text-ink-3">没有找到相关设置</p>}
    </div>}
  </div>
}
