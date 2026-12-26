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
import { hasShortcutModifier } from '@/lib/keyboard'
import { popupHost } from '@/components/ui/modalContext'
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
const GAP = 8
const PART_FORMAT = { minimumIntegerDigits: 2, maximumFractionDigits: 0, useGrouping: false } as const

/** 大幅滚动只走一格，触控板细小位移累计后步进；不排队，避免停手后继续跳。 */
function useWheelStep(ref: RefObject<HTMLDivElement | null>, onStep: (direction: number) => void, enabled = true) {
  const latest = useRef(onStep)
  useLayoutEffect(() => { latest.current = onStep }, [onStep])
  useEffect(() => {
    const element = ref.current
    if (!element || !enabled) return
    let accumulated = 0
    let direction = 0
    let lastEvent = -Infinity
    let lastStep = -Infinity
    const wheel = (event: WheelEvent) => {
      if (event.ctrlKey || event.metaKey || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return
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
  }, [ref, enabled])
}

interface MenuPos {
  top: number
  left: number
  columnHeight: number
}

/**
 * 单列数字滚轮（中间槽高亮）。
 */
function WheelColumn({
  compact = false,
  height,
  onFocus,
  disabled = false,
  min = 0,
  max,
  value,
  onChange,
  labelledBy,
}: {
  compact?: boolean
  height: number
  onFocus: () => void
  disabled?: boolean
  min?: number
  max: number
  value: number
  onChange: (n: number) => void
  labelledBy: string
}) {
  const itemHeight = compact ? 32 : ITEM_H
  const scrollerRef = useRef<HTMLDivElement>(null)
  const touchScroll = useRef(false)
  const gestureValue = useRef<number | null>(null)
  const initialized = useRef(false)
  const drag = useRef<{ y: number; top: number } | null>(null)
  const dragged = useRef(false)

  const stepTo = (next: number) => {
    touchScroll.current = false
    const clamped = Math.max(min, Math.min(max, next))
    if (clamped !== value) onChange(clamped)
  }
  useWheelStep(scrollerRef, direction => stepTo(value + direction), !disabled)

  const top = (value - min) * itemHeight
  useLayoutEffect(() => {
    const el = scrollerRef.current
    if (!el || drag.current || touchScroll.current) return
    const smooth = initialized.current && !window.matchMedia('(prefers-reduced-motion: reduce)').matches
    initialized.current = true
    if (Math.abs(el.scrollTop - top) > 1) {
      el.scrollTo({ top, behavior: smooth ? 'smooth' : 'instant' })
    }
  }, [top])

  const readScroll = (el: HTMLDivElement) => {
    const idx = Math.max(min, Math.min(max, min + Math.round(el.scrollTop / itemHeight)))
    if (idx !== (gestureValue.current ?? value)) onChange(idx)
    gestureValue.current = idx
    return (idx - min) * itemHeight
  }

  const settle = () => {
    const el = scrollerRef.current
    if (!el) return
    const target = readScroll(el)
    gestureValue.current = null
    if (Math.abs(el.scrollTop - target) > 1) {
      el.scrollTo({ top: target, behavior: window.matchMedia('(prefers-reduced-motion: reduce)').matches ? 'instant' : 'smooth' })
    }
  }

  const pad = (height - itemHeight) / 2
  const finishDrag = () => {
    if (!drag.current) return
    drag.current = null
    settle()
  }

  return (
    <div className={`relative ${compact ? 'w-12' : 'w-[64px]'}`}>
      <div
        aria-hidden
        style={{ height: itemHeight }}
        className="pointer-events-none absolute inset-x-0.5 top-1/2 -translate-y-1/2 rounded-[9px] bg-ink-1"
      />
      <div
        ref={scrollerRef}
        role="listbox"
        aria-labelledby={labelledBy}
        aria-activedescendant={`${labelledBy}-${value}`}
        tabIndex={disabled ? -1 : 0}
        aria-disabled={disabled || undefined}
        onFocus={disabled ? undefined : onFocus}
        style={{ height, overflowAnchor: 'none' }}
        className="relative cursor-grab focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent select-none overflow-y-auto overscroll-contain active:cursor-grabbing [-ms-overflow-style:none] [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
        onPointerDown={(event) => {
          if (disabled) { event.preventDefault(); return }
          dragged.current = false
          gestureValue.current = null
          touchScroll.current = event.pointerType !== 'mouse'
          event.currentTarget.scrollTo({ top: event.currentTarget.scrollTop, behavior: 'instant' })
          if (event.pointerType !== 'mouse' || event.button !== 0) return
          const target = event.target as HTMLElement
          event.preventDefault()
          event.currentTarget.focus({ preventScroll: true })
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
        onScroll={(event) => {
          // 仅从手势读取新值，焦点移动、快捷键及程序定位只更新可见位置。
          if (drag.current || touchScroll.current) readScroll(event.currentTarget)
        }}
        onScrollEnd={(event) => {
          if (drag.current) return
          if (touchScroll.current) {
            touchScroll.current = false
            settle()
          } else if (Math.abs(event.currentTarget.scrollTop - top) > 1) {
            event.currentTarget.scrollTo({ top, behavior: 'instant' })
          }
        }}
        onKeyDown={(e) => {
          if (disabled || hasShortcutModifier(e)) return
          const page = Math.max(1, Math.floor(height / itemHeight) - 1)
          let next: number
          switch (e.key) {
            case 'ArrowUp': next = value - 1; break
            case 'ArrowDown': next = value + 1; break
            case 'PageUp': next = value - page; break
            case 'PageDown': next = value + page; break
            case 'Home': next = min; break
            case 'End': next = max; break
            default: return
          }
          e.preventDefault()
          stepTo(next)
        }}
        onPointerUp={() => {
          touchScroll.current = false
          finishDrag()
        }}
        onPointerCancel={finishDrag}
        onLostPointerCapture={finishDrag}
      >
        <div style={{ height: pad }} aria-hidden />
        {Array.from({ length: max - min + 1 }, (_, i) => i + min).map(n => (
          <button
            key={n}
            type="button"
            id={`${labelledBy}-${n}`}
            role="option"
            disabled={disabled}
            tabIndex={-1}
            aria-selected={n === value}
            style={{ height: itemHeight }}
            className={`flex w-full shrink-0 cursor-grab items-center justify-center font-mono ${compact ? 'text-[16px]' : 'text-[21px]'} font-[640] tabular-nums active:cursor-grabbing ${
              n === value ? 'text-surface' : 'text-ink-3'
            }`}
            onClick={() => {
              scrollerRef.current?.focus({ preventScroll: true })
              stepTo(n)
            }}
          >
            {pad2(n)}
          </button>
        ))}
        <div style={{ height: pad }} aria-hidden />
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
  const [pos, setPos] = useState<MenuPos | null>(null)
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
    if (part === 'h') {
      const count = maxHour - minHour + 1
      commit(minHour + (h - minHour + delta + count) % count, m)
    } else {
      const count = maxMinute - minMinute + 1
      commit(h, minMinute + (m - minMinute + delta + count) % count)
    }
  }

  const place = useCallback(() => {
    const el = triggerRef.current
    if (!el) return
    const r = el.getBoundingClientRect()
    const menu = menuRef.current
    const width = menu?.offsetWidth ?? (compact ? 128 : 168)
    const row = compact ? 32 : ITEM_H
    const chrome = menu ? menu.offsetHeight - (menu.querySelector('[role=listbox]')?.clientHeight ?? 0) : compact ? 38 : 42
    // 保留完整的选中行，按视口缩短两侧留白，滚动值仍以原行高计量。
    const columnHeight = Math.max(row, Math.min((compact ? 3 : VISIBLE) * row, window.innerHeight - 2 * GAP - chrome))
    const height = chrome + columnHeight
    const below = window.innerHeight - r.bottom
    const y = below < height + 2 * GAP && r.top > below ? r.top - GAP - height : r.bottom + GAP
    const top = Math.max(GAP, Math.min(y, window.innerHeight - height - GAP))
    const left = Math.max(GAP, Math.min(r.right - width, window.innerWidth - width - GAP))
    setPos(old => old?.top === top && old.left === left && old.columnHeight === columnHeight
      ? old : { top, left, columnHeight })
  }, [compact])

  const focusTrigger = (which: Part) => {
    triggerRef.current?.querySelector<HTMLButtonElement>(`[data-part="${which}"]`)?.focus()
  }

  const focusColumn = (which: Part) => {
    menuRef.current?.querySelectorAll<HTMLElement>('[role=listbox]')[which === 'h' ? 0 : 1]?.focus({ preventScroll: true })
  }

  const openMenu = (which: Part) => {
    setPart(which)
    ensureValue()
    if (open) focusColumn(which)
    else {
      place()
      setOpen(true)
    }
  }

  useLayoutEffect(() => {
    if (!open) return
    place()
    const onScroll = (event: Event) => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) return
      const box = triggerRef.current?.getBoundingClientRect()
      if (box && (box.bottom <= 0 || box.top >= window.innerHeight)) setOpen(false)
      else place()
    }
    window.addEventListener('scroll', onScroll, true)
    window.addEventListener('resize', place)
    return () => {
      window.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', place)
    }
  }, [open, place])

  useLayoutEffect(() => {
    if (open) focusColumn(part)
  }, [open, part])

  useEffect(() => {
    if (!open) return
    const dismiss = (event: Event) => {
      const target = event.target as Node
      if (!triggerRef.current?.contains(target) && !menuRef.current?.contains(target)) setOpen(false)
    }
    document.addEventListener('pointerdown', dismiss)
    document.addEventListener('focusin', dismiss)
    return () => {
      document.removeEventListener('pointerdown', dismiss)
      document.removeEventListener('focusin', dismiss)
    }
  }, [open])

  /** 一体胶囊：当前段反色突出，空值两段弱化。 */
  const segClass = (which: Part) => {
    if (empty && !open) return 'bg-transparent text-ink-3'
    if (part === which) return 'bg-ink-1 text-surface'
    return 'bg-transparent text-ink-1'
  }

  const menu =
    open &&
    pos &&
    createPortal(
      <div
        ref={menuRef}
        role="dialog"
        aria-label="选择时刻"
        onKeyDown={(event) => {
          if (hasShortcutModifier(event)) return
          if (event.key === 'Tab') {
            // 两列间走原生 Tab，离开浮层时从表单原位置继续。
            if (minHour !== maxHour && (event.shiftKey ? part === 'm' : part === 'h')) return
            setOpen(false)
            focusTrigger(event.shiftKey && minHour !== maxHour ? 'h' : 'm')
          } else if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
            event.preventDefault()
            setPart(event.key === 'ArrowLeft' && minHour !== maxHour ? 'h' : 'm')
          } else if (event.key === 'Escape' || event.key === 'Enter' || event.key === ' ') {
            event.preventDefault()
            event.stopPropagation()
            setOpen(false)
            focusTrigger(part)
          }
        }}
        className={`select-pop-in fixed z-50 flex ${compact ? 'gap-1.5 p-2' : 'gap-2 p-2.5'} rounded-xl border border-line bg-popover shadow-popover`}
        style={{ top: pos.top, left: pos.left }}
      >
        <div className="flex flex-col items-center">
          <span id={`${baseId}-h`} className="mb-0.5 text-[12px] font-semibold tracking-wide text-ink-3">
            时
          </span>
          <WheelColumn
            compact={compact}
            height={pos.columnHeight}
            disabled={minHour === maxHour}
            onFocus={() => setPart('h')}
            min={minHour}
            max={maxHour}
            value={h}
            labelledBy={`${baseId}-h`}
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
            height={pos.columnHeight}
            onFocus={() => setPart('m')}
            min={minMinute}
            max={maxMinute}
            value={m}
            labelledBy={`${baseId}-m`}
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
        className={`inline-flex overflow-hidden ${compact ? 'h-9 rounded-[9px]' : 'h-16 rounded-[12px]'} bg-fill`}
        onKeyDown={(e) => {
          if (hasShortcutModifier(e)) return
          if (e.key === 'ArrowUp') {
            e.preventDefault()
            bump(1)
          } else if (e.key === 'ArrowDown') {
            e.preventDefault()
            bump(-1)
          } else if (e.key === 'ArrowLeft') {
            e.preventDefault()
            focusTrigger(minHour === maxHour ? 'm' : 'h')
          } else if (e.key === 'ArrowRight') {
            e.preventDefault()
            focusTrigger('m')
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
          aria-haspopup="dialog"
          aria-expanded={open}
          data-part="h"
          onFocus={() => setPart('h')}
          disabled={minHour === maxHour}
          aria-pressed={part === 'h'}
          onClick={() => openMenu('h')}
          className={`flex items-center justify-center focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent ${compact ? 'min-w-9 px-2.5 text-[14px]' : 'min-w-[3.4rem] px-3.5 text-[29px]'} font-mono font-[640] leading-none tabular-nums tracking-tight transition-colors ${segClass('h')}`}
        >
          {empty && !open ? '––' : <NumberTicker className="block" value={h} format={PART_FORMAT} />}
        </button>
        <button
          type="button"
          aria-label="分"
          aria-haspopup="dialog"
          aria-expanded={open}
          data-part="m"
          onFocus={() => setPart('m')}
          aria-pressed={part === 'm'}
          onClick={() => openMenu('m')}
          className={`flex items-center justify-center focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent ${compact ? 'min-w-9 px-2.5 text-[14px]' : 'min-w-[3.4rem] px-3.5 text-[29px]'} font-mono font-[640] leading-none tabular-nums tracking-tight transition-colors ${segClass('m')}`}
        >
          {empty && !open ? '––' : <NumberTicker className="block" value={m} format={PART_FORMAT} />}
        </button>
      </div>
      {menu}
    </div>
  )
}
