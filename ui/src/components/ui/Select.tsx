import { Fragment, useCallback, useEffect, useEffectEvent, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { isCompositionKey } from '@/lib/keyboard'
import type { KeyboardEvent as ReactKeyboardEvent, ReactElement } from 'react'
import { Check, ExternalLink, GripHorizontal, LoaderCircle, X } from 'lucide-react'
import { createPortal } from 'react-dom'

import { OverflowText } from '@/components/ui/OverflowText'
import { popupHost } from '@/components/ui/modalContext'
import { Tooltip } from '@/components/ui/Tooltip'

/** 下拉的单个选项：description 为标题下说明，hint 为右侧弱化短信息。 */
export interface SelectOption<T> {
  value: T
  label: string
  description?: string
  content?: ReactNode
  hint?: string
  /** 相邻同组的选项共用一条分隔说明；不参与键盘选项索引。 */
  groupLabel?: string
}

/** 菜单相对触发器的定位结果（fixed 定位，随滚动/缩放实时重算）。 */
interface MenuPos {
  anchorX: number
  minWidth: number
  maxHeight: number
  /** 'down' 锚在触发器下方，'up' 向上翻。 */
  placement: 'down' | 'up'
  /** 菜单到视口上沿（向下展开）或下沿（向上展开）的距离。 */
  inset: number
}

const GAP = 6

/** 触发器不变样式（边框/底色/焦点/圆角）；布局（内距/字号/宽度）由 layout 决定。 */
const TRIGGER_BASE =
  'inline-flex items-center gap-2 rounded-[9px] border border-ink-3/30 contrast:border-border-strong bg-field ' +
  'text-ink-1 cursor-pointer transition-colors aria-expanded:bg-selection focus-visible:outline-2 focus-visible:outline-accent ' +
  'focus-visible:-outline-offset-2 disabled:cursor-not-allowed disabled:opacity-45 motion-reduce:transition-none'

/** 未传 className 时的紧凑内联布局（用于句子内嵌的下拉）。 */
const TRIGGER_LAYOUT_DEFAULT = 'px-2.5 py-1.5 text-[14px]'

const TRIGGER_INLINE =
  'inline-flex items-center gap-2 rounded-[9px] border border-transparent bg-transparent ' +
  'text-ink-1 cursor-pointer transition-colors hover:bg-fill aria-expanded:bg-selection focus-visible:outline-2 focus-visible:outline-accent ' +
  'focus-visible:-outline-offset-2 disabled:cursor-not-allowed disabled:opacity-45 motion-reduce:transition-none'

// 等高单行菜单最多显示约 13 行，为滚动预留两侧的余量。键盘指向的行
// 即使位于窗口外也要挂载，才能在同一帧定位并保留 aria-activedescendant。
const WINDOW_ROWS = 36
function optionIndexes(count: number, first: number, active: number, windowed: boolean) {
  const start = windowed ? Math.min(first, count - WINDOW_ROWS) : 0
  const end = windowed ? start + WINDOW_ROWS : count
  const indexes = Array.from({ length: end - start }, (_, offset) => start + offset)
  if (active >= 0 && active < start) indexes.unshift(active)
  if (active >= end && active < count) indexes.push(active)
  return indexes
}

function optionGap(count: number, rowRem: number) {
  return count > 0 ? <li aria-hidden role="presentation" style={{ height: `${count * rowRem}rem` }} /> : null
}

/**
 * 受控单选下拉框（原生 `<select>` 的替代）。
 *
 * 触发器就地渲染，菜单经 `createPortal` 挂到所属弹窗或 `document.body`，按触发器矩形
 * 定位，故不受祖先 `overflow` 裁剪；原生弹层内挂到同一 top layer，空间不足时向上翻。仅用 `theme.css` 的语义
 * token 着色，明暗主题自动跟随。支持键盘（↑/↓/Home/End/Enter/Esc）与可选搜索。
 *
 * 值以 `===` 比较，故 `T` 可为 `number | null` 等，用 `null` 承载「空/不绑定」哨兵。
 * `className` 若传入，将**整体替换**触发器的布局类（内距/字号/宽度/对齐），
 * 例如整行场景传 `"w-full justify-between px-3 py-2 text-[15px]"`；不传则用紧凑内联布局。
 *
 * @typeParam T - 选项值类型。
 */
export function Select<T>({
  value,
  options,
  onChange,
  searchable = false,
  uniformRows,
  placeholder = '请选择',
  className,
  ariaLabel,
  disabled = false,
  busy = false,
  selectedValue,
  appearance = 'boxed',
  floatingTitle, menuHeader, menuWidth,
}: {
  value: T
  floatingTitle?: string
  menuHeader?: ReactNode
  menuWidth?: number
  options: SelectOption<T>[]
  onChange: (value: T) => void
  searchable?: boolean
  /** 无分组且等高的选项，长列表仅挂载可见区域附近的行。 */
  uniformRows?: 'single' | 'double'
  placeholder?: string
  className?: string
  ariaLabel?: string
  disabled?: boolean
  busy?: boolean
  /** 需要把选中值的局部文字单独作为共享元素时，由调用方提供触发器内容。 */
  selectedValue?: ReactNode
  /** 行内设置使用轻量触发器，仅悬停和聚焦提示交互。 */
  appearance?: 'boxed' | 'inline'
}): ReactElement {
  const listId = useId()
  const triggerRef = useRef<HTMLButtonElement>(null)
  const menuRef = useRef<HTMLDivElement>(null)
  const inputRef = useRef<HTMLInputElement>(null)
  const listRef = useRef<HTMLUListElement>(null)
  const scrollIntentRef = useRef<ScrollLogicalPosition | null>(null)

  // open=意图（决定 pop-in / pop-out），mounted=是否在 DOM。
  // 收起先播退场再卸载，故两态分离，与 AccountActions ⋯ 菜单同范式。
  const [open, setOpen] = useState(false)
  const [mounted, setMounted] = useState(false)
  const [pos, setPos] = useState<MenuPos | null>(null)
  const [query, setQuery] = useState('')
  const [highlight, setHighlight] = useState(0)
  const [firstRow, setFirstRow] = useState(0)

  const [floating, setFloating] = useState<{ left: number; top: number } | null>(null)
  const floatingButton = useRef<HTMLButtonElement>(null)
  const isFloating = open && floating !== null
  const triggerVisible = useRef(true)
  const drag = useRef<{ x: number; y: number } | null>(null)
  const clampPosition = useCallback((left: number, top: number) => ({
    left: Math.max(4, Math.min(left, window.innerWidth - (menuRef.current?.offsetWidth ?? menuWidth ?? 0) - 4)),
    top: Math.max(4, Math.min(top, window.innerHeight - (menuRef.current?.offsetHeight ?? 180) - 4)),
  }), [menuWidth])

  const filtered = useMemo(() => {
    if (!searchable || !query) return options
    const needle = query.toLowerCase()
    return options.filter(o => [o.label, o.description, o.hint].some(text => text?.toLowerCase().includes(needle)))
  }, [options, query, searchable])

  const selected = options.find((o) => o.value === value)
  const rowRem = uniformRows === 'double' ? 2.5 : 1.75
  const windowed = !!uniformRows && filtered.length > WINDOW_ROWS * 2
  const indexes = mounted ? optionIndexes(filtered.length, firstRow, highlight, windowed) : []
  const updateWindow = useCallback((list: HTMLElement) => {
    if (!windowed) return
    const row = Math.floor(list.scrollTop * filtered.length / list.scrollHeight)
    setFirstRow(Math.max(0, row - 10))
  }, [windowed, filtered.length])

  const hasHeader = !!menuHeader
  /** 计算菜单定位：默认向下，下方空间不足且上方更宽敞时向上翻。 */
  const place = useCallback(() => {
    const el = triggerRef.current
    if (!el) return
    const r = el.getBoundingClientRect()
    const spaceBelow = window.innerHeight - r.bottom
    const spaceAbove = r.top
    const placement: 'down' | 'up' = spaceBelow < 220 && spaceAbove > spaceBelow ? 'up' : 'down'
    const available = (placement === 'up' ? spaceAbove : spaceBelow) - GAP - 8
    // 矮视口里允许菜单覆盖触发器，避免搜索框和表头挤掉最后一行。
    const minimum = 72 + (searchable ? 40 : 0) + (hasHeader ? 28 : 0)
    const maxHeight = Math.max(0, Math.min(320, window.innerHeight - 16, Math.max(minimum, available)))
    const edge = placement === 'down' ? r.bottom : window.innerHeight - r.top
    const inset = Math.max(8, Math.min(edge + GAP, window.innerHeight - maxHeight - 8))
    const anchorX = appearance === 'inline' ? r.right : r.left
    const minWidth = Math.min(menuWidth ?? r.width, window.innerWidth - 8)
    setPos(old => old?.anchorX === anchorX && old.minWidth === minWidth && old.maxHeight === maxHeight
      && old.placement === placement && old.inset === inset ? old : { anchorX, minWidth, maxHeight, placement, inset })
  }, [menuWidth, appearance, searchable, hasHeader])

  const close = useCallback((refocus: boolean) => {
    // 保留浮窗的位置和标题直到退场结束，避免在原触发器处闪回普通菜单。
    drag.current = null
    setOpen(false)
    if (refocus && triggerVisible.current) triggerRef.current?.focus({ preventScroll: true })
    // reduce-motion 下 select-pop-out 为 none，onAnimationEnd 不触发，即时卸载兜底。
    if (window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) setMounted(false)
  }, [])

  const openMenu = useCallback(() => {
    if (disabled) return
    setFloating(null)
    triggerVisible.current = true
    place()
    // 退场期间保留原筛选，不为已关闭的菜单重建整份列表。
    setQuery('')
    scrollIntentRef.current = 'center'
    const index = Math.max(0, options.findIndex((o) => o.value === value))
    setFirstRow(Math.max(0, index - Math.floor(WINDOW_ROWS / 2)))
    setHighlight(index)
    setMounted(true)
    setOpen(true)
  }, [disabled, place, options, value])

  const detach = () => {
    const rect = (open ? menuRef.current : triggerRef.current)?.getBoundingClientRect()
    if (!rect) return
    if (!open) openMenu()
    setFloating(clampPosition(rect.left, open ? rect.top : rect.bottom + GAP))
    inputRef.current?.focus()
  }
  useLayoutEffect(() => {
    if (!isFloating || !menuRef.current) return
    const fit = () => setFloating(current => {
      if (!current) return null
      const next = clampPosition(current.left, current.top)
      return next.left === current.left && next.top === current.top ? current : next
    })
    const observer = new ResizeObserver(fit)
    observer.observe(menuRef.current)
    window.addEventListener('resize', fit)
    return () => { observer.disconnect(); window.removeEventListener('resize', fit) }
  }, [isFloating, clampPosition])

  // 普通菜单跟随锚点。滚动容器裁掉锚点后，释放焦点，避免按键在屏外重新打开它。
  useLayoutEffect(() => {
    const trigger = triggerRef.current
    if (!open || !trigger) return
    const observer = new IntersectionObserver(entries => {
      const entry = entries.at(-1)
      if (!entry) return
      triggerVisible.current = entry.isIntersecting && entry.intersectionRect.height > 0 && entry.intersectionRect.width > 0
      if (triggerVisible.current || isFloating) return
      const focused = document.activeElement
      if (focused instanceof HTMLElement && (focused === trigger || menuRef.current?.contains(focused))) focused.blur()
      close(false)
    })
    observer.observe(trigger)
    // 浮窗独立停留，关闭时只将焦点交还给仍可见的触发器。
    if (isFloating) return () => observer.disconnect()
    place()
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) return
      place()
    }
    window.addEventListener('scroll', onScroll, true)
    window.addEventListener('resize', onScroll)
    return () => {
      observer.disconnect()
      window.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', onScroll)
    }
  }, [open, isFloating, place, close])

  // 搜索态：打开即聚焦输入框；仅用户修改查询时重置高亮，保留打开时的已选项。
  useEffect(() => {
    if (open && searchable) inputRef.current?.focus()
  }, [open, searchable])

  // 外部点击关闭（触发器与菜单内部不算外部）。
  useEffect(() => {
    if (!open || isFloating) return
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node
      if (triggerRef.current?.contains(t) || floatingButton.current?.contains(t) || menuRef.current?.contains(t)) return
      close(false)
    }
    document.addEventListener('mousedown', onDown)
    return () => document.removeEventListener('mousedown', onDown)
  }, [open, isFloating, close])

  const previous = useRef<{ options: SelectOption<T>[]; query: string; rowRem: number } | null>(null)
  const reveal = useCallback((index: number, block: ScrollLogicalPosition) => {
    const target = document.getElementById(`${listId}-opt-${index}`)
    target?.scrollIntoView({ block, behavior: 'instant' })
    if (target?.parentElement) updateWindow(target.parentElement)
  }, [listId, updateWindow])

  // 查询不变但外部数据刷新时，按值保留高亮。原项消失则采用最近的有效行。
  useLayoutEffect(() => {
    const last = previous.current
    previous.current = open ? { options: filtered, query, rowRem } : null
    if (!open) return
    if (last && last.query === query && last.options !== filtered) {
      const old = last.options[highlight]
      const found = old ? filtered.findIndex(item => item.value === old.value) : -1
      const next = found >= 0 ? found : Math.max(0, Math.min(highlight, filtered.length - 1))
      if (next !== highlight) {
        scrollIntentRef.current = 'nearest'
        setHighlight(next)
        return
      }
      if (found < 0 || last.rowRem !== rowRem) scrollIntentRef.current = 'nearest'
    }
    const block = scrollIntentRef.current
    scrollIntentRef.current = null
    if (block) reveal(highlight, block)
  }, [open, highlight, query, filtered, rowRem, reveal])

  const revealAfterResize = useEffectEvent(() => reveal(highlight, 'nearest'))
  useLayoutEffect(() => {
    const list = listRef.current
    if (!open || !list) return
    let height = list.clientHeight
    const observer = new ResizeObserver(() => {
      const next = list.clientHeight
      if (next < height) revealAfterResize()
      height = next
    })
    observer.observe(list)
    return () => observer.disconnect()
  }, [open])

  const choose = (opt: SelectOption<T>) => {
    onChange(opt.value)
    if (floating) inputRef.current?.focus()
    else close(true)
  }

  /** 打开态的键盘导航；触发器（非搜索）与搜索输入框共用。 */
  const onNavKey = (e: ReactKeyboardEvent) => {
    if (isCompositionKey(e.nativeEvent)) {
      e.stopPropagation()
      return
    }
    if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) {
      e.preventDefault()
      const last = Math.max(0, filtered.length - 1)
      const next = e.key === 'ArrowDown' ? Math.min(last, highlight + 1)
        : e.key === 'ArrowUp' ? Math.max(0, highlight - 1)
        : e.key === 'End' ? last : 0
      if (next === highlight) reveal(next, 'nearest')
      else {
        scrollIntentRef.current = 'nearest'
        setHighlight(next)
      }
    } else if (e.key === 'Enter' || (e.key === ' ' && !searchable)) {
      e.preventDefault()
      const opt = filtered[highlight]
      if (opt) choose(opt)
    } else if (e.key === 'Escape') {
      e.preventDefault()
      close(true)
    } else if (e.key === 'Tab' && !floating) {
      // 搜索框在 portal 里，先回到触发器，让浏览器从原表单位置继续 Tab。
      close(true)
    }
  }

  /** 触发器键盘：关闭态回车/空格/↑↓ 打开；打开且非搜索时走导航。 */
  const onTriggerKey = (e: ReactKeyboardEvent) => {
    if (!open) {
      if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
        e.preventDefault()
        openMenu()
      }
      return
    }
    if (!searchable) onNavKey(e)
  }

  const activeDesc = open && filtered[highlight] ? `${listId}-opt-${highlight}` : undefined

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        role={searchable ? undefined : 'combobox'}
        disabled={disabled}
        aria-haspopup="listbox"
        aria-controls={open ? listId : undefined}
        aria-expanded={open}
        aria-busy={busy || undefined}
        aria-label={ariaLabel}
        aria-activedescendant={!searchable ? activeDesc : undefined}
        className={`${appearance === 'inline' ? TRIGGER_INLINE : TRIGGER_BASE} ${className ?? TRIGGER_LAYOUT_DEFAULT}`}
        onClick={() => (open ? close(false) : openMenu())}
        onKeyDown={onTriggerKey}
      >
        <span className={`min-w-0 text-left ${selected ? '' : 'text-ink-3'}`}>
          {selectedValue ?? <OverflowText text={selected ? selected.label : placeholder} />}
          {selected?.description && (
            <OverflowText text={selected.description} className="mt-0.5 text-[13px] font-normal text-ink-3" />
          )}
        </span>
        {busy ? <LoaderCircle aria-hidden className="ml-auto size-3 flex-none animate-spin text-ink-3 motion-reduce:animate-none" /> : <svg
          viewBox="0 0 12 12"
          aria-hidden
          className={`ml-auto h-3 w-3 flex-none text-ink-3 transition-transform duration-150 motion-reduce:transition-none ${open ? 'rotate-180' : ''}`}
        >
          <path
            d="M2.5 4.5 6 8l3.5-3.5"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>}
      </button>

      {floatingTitle && <Tooltip content={`浮动显示${floatingTitle}`}><button ref={floatingButton} type="button" aria-label={`浮动显示${floatingTitle}`} aria-pressed={isFloating}
        className="inline-grid size-7 min-h-0! place-items-center rounded text-ink-2 hover:bg-fill hover:text-accent focus-visible:outline-accent"
        onClick={() => isFloating ? inputRef.current?.focus() : detach()}><ExternalLink size={14} /></button></Tooltip>}
      {mounted &&
        pos &&
        createPortal(
          <div
            ref={menuRef}
            role={floating ? 'dialog' : undefined}
            aria-label={floating ? floatingTitle : undefined}
            onKeyDown={event => {
              if (floating && !event.defaultPrevented && event.key === 'Escape') { event.preventDefault(); close(true) }
            }}
            inert={!open}
            // 可常驻的品种浮窗属于工作区，必须低于主导航遮罩和模态窗口。
            className={`${open ? 'select-pop-in' : 'select-pop-out'} fixed ${floatingTitle ? 'z-[25]' : 'z-50'} flex max-w-[calc(100vw-8px)] flex-col overflow-hidden rounded-xl border border-line contrast:border-border-strong bg-popover shadow-popover`}
            onAnimationEnd={() => {
              if (!open) setMounted(false)
            }}
            style={{
              left: floating?.left ?? 0,
              // 行内菜单对齐右沿，表单菜单对齐左沿。100% 是菜单实际宽度，含长选项和滚动条。
              translate: floating ? undefined : `clamp(4px, ${pos.anchorX}px${appearance === 'inline' ? ' - 100%' : ''}, 100vw - 100% - 4px) 0`,
              width: menuWidth ?? (searchable && appearance === 'boxed' ? Math.max(180, pos.minWidth) : 'max-content'),
              minWidth: pos.minWidth,
              maxHeight: floating ? 'min(22rem, calc(100dvh - 8px))' : pos.maxHeight,
              ...(floating ? { top: floating.top } : pos.placement === 'down'
                ? { top: pos.inset }
                : { bottom: pos.inset }),
            }}
          >
            {floating && <div className="flex items-center justify-between border-b border-line px-2 py-1">
              <div className="flex flex-1 touch-none cursor-move select-none items-center gap-2 text-xs font-medium"
                onPointerDown={e => { if (e.button === 0) { drag.current = { x: e.clientX - floating.left, y: e.clientY - floating.top }; e.currentTarget.setPointerCapture(e.pointerId) } }}
                onPointerMove={e => { if (drag.current) setFloating(clampPosition(e.clientX - drag.current.x, e.clientY - drag.current.y)) }}
                onLostPointerCapture={() => { drag.current = null }}>
                <GripHorizontal size={14} />{floatingTitle}
              </div>
              <button type="button" aria-label="关闭浮窗" className="grid size-6 place-items-center rounded hover:bg-fill" onClick={() => close(true)}><X size={14} /></button>
            </div>}
            {searchable && (
              <div className="flex shrink-0 items-center gap-1 border-b border-line px-3.5 focus-within:border-accent">
                <input
                  ref={inputRef}
                  role="combobox"
                  aria-expanded={open}
                  aria-controls={listId}
                  aria-autocomplete="list"
                  value={query}
                  onChange={(e) => {
                    scrollIntentRef.current = 'nearest'
                    setQuery(e.target.value)
                    setFirstRow(0)
                    setHighlight(0)
                  }}
                  onKeyDown={onNavKey}
                  placeholder="搜索…"
                  aria-label="搜索选项"
                  aria-activedescendant={activeDesc}
                  className="min-w-0 flex-1 border-0 bg-transparent py-2 text-sm text-ink-1 outline-none placeholder:text-ink-3"
                />
                {floatingTitle && !floating && <Tooltip content="转为浮窗"><button type="button" aria-label="转为浮窗" className="grid size-7 shrink-0 place-items-center rounded text-ink-2 hover:bg-option-hover" onClick={detach}><ExternalLink size={14} /></button></Tooltip>}
              </div>
            )}
            {menuHeader}
            <ul ref={listRef} id={listId} role="listbox" aria-label={ariaLabel ?? placeholder}
              onScroll={windowed ? event => updateWindow(event.currentTarget) : undefined}
              style={windowed ? { overflowAnchor: 'none' } : undefined}
              className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-1">
              {filtered.length === 0 && (
                <li className="px-2.5 py-2 text-[14px] text-ink-3">无匹配</li>
              )}
              {indexes.map((i, offset) => {
                const o = filtered[i]
                const isSelected = o.value === value
                const isActive = i === highlight
                return (
                  <Fragment key={i}>
                    {windowed && optionGap(i - (indexes[offset - 1] ?? -1) - 1, rowRem)}
                    {o.groupLabel && o.groupLabel !== filtered[i - 1]?.groupLabel && (
                      <li role="presentation" aria-hidden="true" className="mt-1 border-t border-line px-2.5 pt-2 pb-1 text-[12px] text-ink-3">
                        {o.groupLabel}
                      </li>
                    )}
                    <li
                      id={`${listId}-opt-${i}`}
                      role="option"
                      aria-setsize={windowed ? filtered.length : undefined}
                      aria-posinset={windowed ? i + 1 : undefined}
                      aria-selected={isSelected}
                      aria-description={o.groupLabel}
                      // 键盘滚动会在静止的指针下触发 enter，只有主动移动才切换高亮。
                      onPointerMove={event => {
                        if (event.pointerType === 'touch' || isActive) return
                        scrollIntentRef.current = null
                        setHighlight(i)
                      }}
                      onClick={() => choose(o)}
                      className={`flex ${uniformRows === 'double' ? 'min-h-10 items-center' : 'min-h-7 items-start'} cursor-pointer gap-2 rounded-lg px-2.5 py-1 text-sm leading-5 ${
                        isActive ? 'bg-option-hover' : ''
                      } text-ink-1`}
                    >
                      <span className="min-w-0 flex-1">
                        {o.content ?? <OverflowText text={o.label} />}
                        {o.description && (
                          <OverflowText text={o.description} className={`mt-0.5 text-[13px] font-normal ${isActive ? 'text-ink-2' : 'text-ink-3'}`} />
                        )}
                      </span>
                      {o.hint && <span className={`min-w-0 max-w-[55vw] text-right text-[13px] wrap-anywhere ${isActive ? 'text-ink-2' : 'text-ink-3'}`}>{o.hint}</span>}
                      <Check aria-hidden="true" size={16} className={`mt-0.5 shrink-0 text-accent ${isSelected ? '' : 'invisible'}`} />
                    </li>
                  </Fragment>
                )
              })}
              {windowed && optionGap(filtered.length - indexes.at(-1)! - 1, rowRem)}
            </ul>
          </div>,
          popupHost(triggerRef.current),
        )}
    </>
  )
}
