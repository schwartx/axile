import { Fragment, useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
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
  /** 触发器上/下边缘的视口坐标，供 up/down 分别定位。 */
  anchorTop: number
  anchorBottom: number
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
  const scrollIntentRef = useRef<ScrollLogicalPosition | null>(null)

  // open=意图（决定 pop-in / pop-out），mounted=是否在 DOM。
  // 收起先播退场再卸载，故两态分离，与 AccountActions ⋯ 菜单同范式。
  const [open, setOpen] = useState(false)
  const [mounted, setMounted] = useState(false)
  const [pos, setPos] = useState<MenuPos | null>(null)
  const [query, setQuery] = useState('')
  const [highlight, setHighlight] = useState(0)

  const [floating, setFloating] = useState<{ left: number; top: number } | null>(null)
  const floatingButton = useRef<HTMLButtonElement>(null)
  const isFloating = floating !== null
  const drag = useRef<{ x: number; y: number } | null>(null)
  const clampPosition = useCallback((left: number, top: number) => ({
    left: Math.max(4, Math.min(left, window.innerWidth - (menuRef.current?.offsetWidth ?? menuWidth ?? 0) - 4)),
    top: Math.max(4, Math.min(top, window.innerHeight - (menuRef.current?.offsetHeight ?? 180) - 4)),
  }), [menuWidth])

  const filtered =
    searchable && query
      ? options.filter((o) => {
          const needle = query.toLowerCase()
          return [o.label, o.description, o.hint].some((text) => text?.toLowerCase().includes(needle))
        })
      : options

  const selected = options.find((o) => o.value === value)

  /** 计算菜单定位：默认向下，下方空间不足且上方更宽敞时向上翻。 */
  const place = useCallback(() => {
    const el = triggerRef.current
    if (!el) return
    const r = el.getBoundingClientRect()
    const spaceBelow = window.innerHeight - r.bottom
    const spaceAbove = r.top
    const placement: 'down' | 'up' = spaceBelow < 220 && spaceAbove > spaceBelow ? 'up' : 'down'
    const avail = (placement === 'up' ? spaceAbove : spaceBelow) - GAP - 8
    setPos({
      anchorX: appearance === 'inline' ? r.right : r.left,
      minWidth: Math.min(menuWidth ?? r.width, window.innerWidth - 8),
      maxHeight: Math.max(0, Math.min(320, avail)),
      placement,
      anchorTop: r.top,
      anchorBottom: r.bottom,
    })
  }, [menuWidth, appearance])

  const close = useCallback((refocus: boolean) => {
    setFloating(null)
    setOpen(false)
    setQuery('')
    if (refocus) triggerRef.current?.focus({ preventScroll: true })
    // reduce-motion 下 select-pop-out 为 none，onAnimationEnd 不触发，即时卸载兜底。
    if (window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) setMounted(false)
  }, [])

  const openMenu = useCallback(() => {
    if (disabled) return
    place()
    scrollIntentRef.current = 'center'
    setHighlight(Math.max(0, options.findIndex((o) => o.value === value)))
    setMounted(true)
    setOpen(true)
  }, [disabled, place, options, value])

  const detach = () => {
    const rect = (menuRef.current ?? triggerRef.current)?.getBoundingClientRect()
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

  // 打开时：定位随滚动/缩放实时重算（capture 捕获任意祖先滚动）。
  useLayoutEffect(() => {
    if (!open) return
    place()
    const onScroll = () => place()
    window.addEventListener('scroll', onScroll, true)
    window.addEventListener('resize', onScroll)
    return () => {
      window.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', onScroll)
    }
  }, [open, place])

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

  // 打开时居中，键盘和搜索仅确保可见；鼠标悬停不驱动滚动。
  useLayoutEffect(() => {
    const block = scrollIntentRef.current
    if (!open || !block) return
    scrollIntentRef.current = null
    document.getElementById(`${listId}-opt-${highlight}`)?.scrollIntoView({ block, behavior: 'instant' })
  }, [open, highlight, query, listId])

  const choose = (opt: SelectOption<T>) => {
    onChange(opt.value)
    if (floating) inputRef.current?.focus()
    else close(true)
  }

  /** 打开态的键盘导航；触发器（非搜索）与搜索输入框共用。 */
  const onNavKey = (e: ReactKeyboardEvent) => {
    if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) {
      scrollIntentRef.current = 'nearest'
    }
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      setHighlight((h) => Math.min(filtered.length - 1, h + 1))
    } else if (e.key === 'ArrowUp') {
      e.preventDefault()
      setHighlight((h) => Math.max(0, h - 1))
    } else if (e.key === 'Home') {
      e.preventDefault()
      setHighlight(0)
    } else if (e.key === 'End') {
      e.preventDefault()
      setHighlight(filtered.length - 1)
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

      {floatingTitle && <Tooltip content={`浮动显示${floatingTitle}`}><button ref={floatingButton} type="button" aria-label={`浮动显示${floatingTitle}`} aria-pressed={!!floating}
        className="inline-grid size-7 min-h-0! place-items-center rounded text-ink-2 hover:bg-fill hover:text-accent focus-visible:outline-accent"
        onClick={() => floating ? inputRef.current?.focus() : detach()}><ExternalLink size={14} /></button></Tooltip>}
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
            className={`${open ? 'select-pop-in' : 'select-pop-out'} fixed z-50 flex max-w-[calc(100vw-8px)] flex-col overflow-hidden rounded-xl border border-line contrast:border-border-strong bg-popover shadow-popover`}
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
                ? { top: pos.anchorBottom + GAP }
                : { bottom: window.innerHeight - pos.anchorTop + GAP }),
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
            <ul id={listId} role="listbox" aria-label={ariaLabel ?? placeholder} className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-1">
              {filtered.length === 0 && (
                <li className="px-2.5 py-2 text-[14px] text-ink-3">无匹配</li>
              )}
              {filtered.map((o, i) => {
                const isSelected = o.value === value
                const isActive = i === highlight
                return (
                  <Fragment key={i}>
                    {o.groupLabel && o.groupLabel !== filtered[i - 1]?.groupLabel && (
                      <li role="presentation" aria-hidden="true" className="mt-1 border-t border-line px-2.5 pt-2 pb-1 text-[12px] text-ink-3">
                        {o.groupLabel}
                      </li>
                    )}
                    <li
                      id={`${listId}-opt-${i}`}
                      role="option"
                      aria-selected={isSelected}
                      aria-description={o.groupLabel}
                      onMouseEnter={() => {
                        scrollIntentRef.current = null
                        setHighlight(i)
                      }}
                      onClick={() => choose(o)}
                      className={`flex min-h-7 cursor-pointer items-start gap-2 rounded-lg px-2.5 py-1 text-sm leading-5 ${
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
            </ul>
          </div>,
          popupHost(triggerRef.current),
        )}
    </>
  )
}
