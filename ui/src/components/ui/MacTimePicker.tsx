/**
 * Mac 闹钟风格的时刻选择：双段大数字胶囊（时 | 分）。
 *
 * 点按打开双列滚轮；菜单经 portal 挂到所属浮层，避免被祖先 overflow 裁切
 * （与 Select 同款策略）。着色仅用 theme token。
 */

import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ReactElement,
  type RefObject,
} from 'react'
import { createPortal } from 'react-dom'
import { popupHost } from '@/components/ui/modalContext'
import { trackPanel } from '@/components/ui/panelPosition'
import { NumberTicker } from '@/components/ui/NumberTicker'

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

function parseHm(value: string): { h: number; m: number } | null {
  const m = /^(\d{1,2}):(\d{2})$/.exec(value.trim())
  if (!m) return null
  const h = Number(m[1])
  const min = Number(m[2])
  if (h < 0 || h > 23 || min < 0 || min > 59) return null
  return { h, m: min }
}

type Part = 'h' | 'm'

const ITEM_H = 36
const VISIBLE = 5
const PART_FORMAT = { minimumIntegerDigits: 2, maximumFractionDigits: 0, useGrouping: false } as const

/** 大幅滚动只走一格，触控板细小位移累计后步进；不排队，避免停手后继续跳。 */
function useWheelStep(ref: RefObject<HTMLDivElement | null>, onStep: (direction: number) => void) {
  const latest = useRef(onStep)
  useLayoutEffect(() => { latest.current = onStep }, [onStep])
  useEffect(() => {
    const element = ref.current
    if (!element) return
    let accumulated = 0
    let direction = 0
    let lastEvent = -Infinity
    let lastStep = -Infinity
    const wheel = (event: WheelEvent) => {
      if (event.altKey || event.ctrlKey || event.metaKey || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return
      event.preventDefault()
      const now = performance.now()
      const nextDirection = Math.sign(event.deltaY)
      if (now - lastEvent > 200 || nextDirection !== direction) {
        accumulated = 0
        lastStep = -Infinity
      }
      direction = nextDirection
      lastEvent = now
      accumulated += event.deltaY * (event.deltaMode === 0 ? 1 : 32)
      if (Math.abs(accumulated) < 32 || now - lastStep < 80) return
      accumulated = 0
      lastStep = now
      latest.current(direction)
    }
    element.addEventListener('wheel', wheel, { passive: false })
    return () => element.removeEventListener('wheel', wheel)
  }, [ref])
}

/**
 * 单列数字滚轮（中间槽高亮）。
 */
function WheelColumn({
  compact = false,
  min = 0,
  max,
  value,
  onChange,
  labelledBy,
  columnRef,
  onFocus,
}: {
  compact?: boolean
  min?: number
  max: number
  value: number
  onChange: (n: number) => void
  labelledBy: string
  columnRef: RefObject<HTMLDivElement | null>
  onFocus: () => void
}) {
  const itemHeight = compact ? 32 : ITEM_H
  const scrollerRef = useRef<HTMLDivElement>(null)
  const scrollTarget = useRef<number | null>(null)
  const scrolledValue = useRef<number | null>(null)
  const initialized = useRef(false)
  const drag = useRef<{ y: number; top: number } | null>(null)
  const dragged = useRef(false)

  useWheelStep(scrollerRef, direction => {
    const next = Math.max(min, Math.min(max, value + direction))
    if (next !== value) onChange(next)
  })

  useEffect(() => {
    const el = scrollerRef.current
    const fromScroll = scrolledValue.current === value
    scrolledValue.current = null
    if (!el || drag.current || fromScroll) return
    const top = (value - min) * itemHeight
    const smooth = initialized.current && !window.matchMedia('(prefers-reduced-motion: reduce)').matches
    initialized.current = true
    if (Math.abs(el.scrollTop - top) > 1) {
      scrollTarget.current = top
      el.scrollTo({ top, behavior: smooth ? 'smooth' : 'instant' })
    }
  }, [value, min, itemHeight])

  const settle = () => {
    const el = scrollerRef.current
    if (!el) return
    const idx = Math.max(min, Math.min(max, min + Math.round(el.scrollTop / itemHeight)))
    scrollTarget.current = (idx - min) * itemHeight
    el.scrollTo({ top: scrollTarget.current, behavior: window.matchMedia('(prefers-reduced-motion: reduce)').matches ? 'instant' : 'smooth' })
    if (idx !== value) onChange(idx)
  }

  const visible = compact ? 3 : VISIBLE
  const pad = <div aria-hidden style={{ height: `calc(50% - ${itemHeight / 2}px)` }} />
  const finishDrag = () => {
    if (!drag.current) return
    drag.current = null
    settle()
  }

  return (
    // 键盘焦点留在外层，浏览器的组合键默认滚动不会改变内部滚轮选值。
    <div
      ref={columnRef}
      role="listbox"
      aria-labelledby={labelledBy}
      aria-activedescendant={`${labelledBy}-${value}`}
      tabIndex={min === max ? -1 : 0}
      aria-disabled={min === max || undefined}
      onFocus={onFocus}
      onKeyDown={(e) => {
        if (e.altKey || e.ctrlKey || e.metaKey || min === max) return
        let next: number
        if (e.key === 'ArrowUp') next = Math.max(min, value - 1)
        else if (e.key === 'ArrowDown') next = Math.min(max, value + 1)
        else if (e.key === 'Home') next = min
        else if (e.key === 'End') next = max
        else return
        e.preventDefault()
        if (next !== value) onChange(next)
      }}
      className={`relative rounded-md focus-visible:outline-2 focus-visible:outline-accent ${compact ? 'w-12' : 'w-[64px]'}`}
    >
      <div
        aria-hidden
        style={{ height: itemHeight }}
        className="pointer-events-none absolute inset-x-0.5 top-1/2 -translate-y-1/2 rounded-[9px] bg-ink-1"
      />
      <div
        ref={scrollerRef}
        tabIndex={-1}
        style={{ height: `clamp(${itemHeight}px, calc(var(--wheel-space, 100dvh) - ${compact ? 38 : 42}px), ${itemHeight * visible}px)` }}
        className="relative [overflow-anchor:none] cursor-grab select-none overflow-y-auto overscroll-contain active:cursor-grabbing [-ms-overflow-style:none] [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
        onPointerDown={(event) => {
          if (min === max) return
          dragged.current = false
          scrollTarget.current = null
          event.currentTarget.scrollTo({ top: event.currentTarget.scrollTop, behavior: 'instant' })
          if (event.pointerType !== 'mouse' || event.button !== 0) return
          const target = event.target as HTMLElement
          event.preventDefault()
          columnRef.current?.focus({ preventScroll: true })
          drag.current = { y: event.clientY, top: event.currentTarget.scrollTop }
          target.setPointerCapture(event.pointerId)
        }}
        onPointerMove={(event) => {
          if (!drag.current) return
          const distance = drag.current.y - event.clientY
          if (!dragged.current && Math.abs(distance) < 4) return
          dragged.current = true
          event.currentTarget.scrollTop = drag.current.top + distance
        }}
        onClickCapture={(event) => {
          if (!dragged.current || event.detail === 0) return
          event.preventDefault()
          event.stopPropagation()
        }}
        onScroll={() => {
          const el = scrollerRef.current
          if (!el) return
          if (scrollTarget.current !== null) {
            if (Math.abs(el.scrollTop - scrollTarget.current) < 1) scrollTarget.current = null
            return
          }
          const idx = Math.max(min, Math.min(max, min + Math.round(el.scrollTop / itemHeight)))
          if (idx !== value) {
            scrolledValue.current = idx
            onChange(idx)
          }
        }}
        onPointerUp={() => { drag.current = null; settle() }}
        onPointerCancel={finishDrag}
        onLostPointerCapture={finishDrag}
      >
        {pad}
        {Array.from({ length: max - min + 1 }, (_, i) => i + min).map(n => (
          <button
            key={n}
            type="button"
            id={`${labelledBy}-${n}`}
            role="option"
            tabIndex={-1}
            aria-selected={n === value}
            style={{ height: itemHeight }}
            className={`flex w-full shrink-0 cursor-grab items-center justify-center font-mono ${compact ? 'text-[16px]' : 'text-[21px]'} font-[640] tabular-nums active:cursor-grabbing ${
              n === value ? 'text-surface' : 'text-ink-3'
            }`}
            onClick={() => { if (n !== value) onChange(n) }}
          >
            {pad2(n)}
          </button>
        ))}
        {pad}
      </div>
      <div aria-hidden className={`pointer-events-none absolute inset-x-0 top-0 ${compact ? 'h-6' : 'h-12'} bg-gradient-to-b from-surface to-transparent`} />
      <div aria-hidden className={`pointer-events-none absolute inset-x-0 bottom-0 ${compact ? 'h-6' : 'h-12'} bg-gradient-to-t from-surface to-transparent`} />
    </div>
  )
}

/**
 * Mac 风格时刻选择器。
 */
export function MacTimePicker({
  value,
  onChange,
  className = '',
  min = '00:00',
  max = '23:59',
  ariaLabel = '时刻',
  compact = false,
}: {
  value: string
  onChange: (value: string) => void
  className?: string
  min?: string
  max?: string
  ariaLabel?: string
  compact?: boolean
}): ReactElement {
  const parsed = parseHm(value)
  const lower = parseHm(min) ?? { h: 0, m: 0 }
  const upper = parseHm(max) ?? { h: 23, m: 59 }
  const minTime = lower.h * 60 + lower.m
  const maxTime = Math.max(minTime, upper.h * 60 + upper.m)
  const current = Math.max(minTime, Math.min(maxTime, (parsed?.h ?? 8) * 60 + (parsed?.m ?? 0)))
  const h = Math.floor(current / 60)
  const m = current % 60
  const minHour = lower.h
  const maxHour = Math.floor(maxTime / 60)
  const minMinute = h === minHour ? lower.m : 0
  const maxMinute = h === maxHour ? maxTime % 60 : 59
  const empty = !parsed

  const [part, setPart] = useState<Part>(minHour === maxHour ? 'm' : 'h')
  const [open, setOpen] = useState(false)
  const hourRef = useRef<HTMLDivElement>(null)
  const minuteRef = useRef<HTMLDivElement>(null)
  const triggerRef = useRef<HTMLDivElement>(null)
  const menuRef = useRef<HTMLDivElement>(null)
  const baseId = useId()

  const commit = useCallback(
    (nh: number, nm: number) => {
      const total = Math.max(minTime, Math.min(maxTime, nh * 60 + nm))
      onChange(`${pad2(Math.floor(total / 60))}:${pad2(total % 60)}`)
    },
    [onChange, minTime, maxTime],
  )

  const ensureValue = () => {
    if (empty) commit(h, m)
  }

  const bump = (delta: number) => {
    ensureValue()
    if (part === 'h') {
      const count = maxHour - minHour + 1
      commit(minHour + (h - minHour + delta + count) % count, m)
    } else {
      const count = maxMinute - minMinute + 1
      commit(h, minMinute + (m - minMinute + delta + count) % count)
    }
  }

  const openMenu = (which: Part) => {
    setPart(which)
    ensureValue()
    setOpen(true)
  }

  useLayoutEffect(() => {
    const anchor = triggerRef.current, menu = menuRef.current
    if (!open || !anchor || !menu) return
    const stop = trackPanel(anchor, menu, 'wheel')
    const observer = new IntersectionObserver(([entry]) => {
      if (!entry.isIntersecting) setOpen(false)
    })
    observer.observe(anchor)
    const outside = (e: Event) => {
      if (e.target instanceof Node && !anchor.contains(e.target) && !menu.contains(e.target)) setOpen(false)
    }
    document.addEventListener('pointerdown', outside)
    document.addEventListener('focusin', outside)
    return () => {
      stop()
      observer.disconnect()
      document.removeEventListener('pointerdown', outside)
      document.removeEventListener('focusin', outside)
    }
  }, [open])

  useLayoutEffect(() => {
    if (!open) return
    const column = part === 'h' && minHour !== maxHour ? hourRef : minuteRef
    column.current?.focus({ preventScroll: true })
  }, [open, part, minHour, maxHour])

  /** 一体胶囊：当前段反色突出，空值两段弱化。 */
  const segClass = (which: Part) => {
    if (empty && !open) return 'bg-transparent text-ink-3'
    if (part === which) return 'bg-ink-1 text-surface'
    return 'bg-transparent text-ink-1'
  }

  const menu =
    open &&
    createPortal(
      <div
        ref={menuRef}
        role="dialog"
        aria-label="选择时刻"
        onKeyDown={(event) => {
          if (event.altKey || event.ctrlKey || event.metaKey) return
          if (event.key === 'Tab') {
            // 弹层位于表单末尾，跨列保留原生 Tab，离开时先把焦点还给原入口。
            if (minHour !== maxHour && (event.shiftKey ? part === 'm' : part === 'h')) return
          } else if (event.key === 'Escape' || event.key === 'Enter' || event.key === ' ') {
            event.preventDefault()
            event.stopPropagation()
          } else return
          setOpen(false)
          triggerRef.current?.focus({ preventScroll: true })
        }}
        className={`select-pop-in fixed z-50 flex ${compact ? 'gap-1.5 p-2' : 'gap-2 p-2.5'} rounded-xl border border-line bg-popover shadow-popover`}
      >
        <div className="flex flex-col items-center">
          <span id={`${baseId}-h`} className="mb-0.5 text-[12px] font-semibold tracking-wide text-ink-3">
            时
          </span>
          <WheelColumn
            compact={compact}
            min={minHour}
            max={maxHour}
            value={h}
            labelledBy={`${baseId}-h`}
            columnRef={hourRef}
            onFocus={() => setPart('h')}
            onChange={(nh) => {
              setPart('h')
              commit(nh, m)
            }}
          />
        </div>
        <div className="w-px self-stretch bg-line" aria-hidden />
        <div className="flex flex-col items-center">
          <span id={`${baseId}-m`} className="mb-0.5 text-[12px] font-semibold tracking-wide text-ink-3">
            分
          </span>
          <WheelColumn
            compact={compact}
            min={minMinute}
            max={maxMinute}
            value={m}
            labelledBy={`${baseId}-m`}
            columnRef={minuteRef}
            onFocus={() => setPart('m')}
            onChange={(nm) => {
              setPart('m')
              commit(h, nm)
            }}
          />
        </div>
      </div>,
      popupHost(triggerRef.current),
    )

  return (
    <div className={`inline-flex ${className}`}>
      <div
        ref={triggerRef}
        role="group"
        aria-label={ariaLabel}
        aria-expanded={open}
        tabIndex={0}
        className={`inline-flex overflow-hidden ${compact ? 'h-9 rounded-[9px]' : 'h-16 rounded-[12px]'} bg-fill outline-none focus-visible:shadow-[0_0_0_2px_var(--color-accent)]`}
        onKeyDown={(e) => {
          if (e.altKey || e.ctrlKey || e.metaKey) return
          if (e.key === 'ArrowUp') {
            e.preventDefault()
            bump(1)
          } else if (e.key === 'ArrowDown') {
            e.preventDefault()
            bump(-1)
          } else if (e.key === 'ArrowLeft') {
            e.preventDefault()
            setPart(minHour === maxHour ? 'm' : 'h')
          } else if (e.key === 'ArrowRight') {
            e.preventDefault()
            setPart('m')
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault()
            if (open) setOpen(false)
            else openMenu(part)
          } else if (e.key === 'Escape' && open) {
            e.preventDefault()
            e.stopPropagation()
            setOpen(false)
          }
        }}
      >
        <button
          type="button"
          aria-label="时"
          tabIndex={-1}
          disabled={minHour === maxHour}
          aria-pressed={part === 'h'}
          onClick={() => openMenu('h')}
          className={`flex items-center justify-center ${compact ? 'min-w-9 px-2.5 text-[14px]' : 'min-w-[3.4rem] px-3.5 text-[29px]'} font-mono font-[640] leading-none tabular-nums tracking-tight transition-colors ${segClass('h')}`}
        >
          {empty && !open ? '––' : <NumberTicker className="block" value={h} format={PART_FORMAT} />}
        </button>
        <button
          type="button"
          aria-label="分"
          tabIndex={-1}
          aria-pressed={part === 'm'}
          onClick={() => openMenu('m')}
          className={`flex items-center justify-center ${compact ? 'min-w-9 px-2.5 text-[14px]' : 'min-w-[3.4rem] px-3.5 text-[29px]'} font-mono font-[640] leading-none tabular-nums tracking-tight transition-colors ${segClass('m')}`}
        >
          {empty && !open ? '––' : <NumberTicker className="block" value={m} format={PART_FORMAT} />}
        </button>
      </div>
      {menu}
    </div>
  )
}
