import { cloneElement, useCallback, useEffect, useEffectEvent, useId, useLayoutEffect, useRef, useState } from 'react'
import type { ReactElement, ReactNode, Ref } from 'react'
import { createPortal } from 'react-dom'
import { popupHost } from '@/components/ui/modalContext'

/** 悬浮卡相对锚点的定位（fixed，随滚动/缩放实时重算）。 */
interface TipPos {
  /** 锚点水平中点的视口坐标（卡片以此为中心，再做视口夹取）。 */
  centerX: number
  /** 按实测高度选择方向并限制在视口内的卡片顶边。 */
  top: number
  /** 'up' 卡在锚点上方，'down' 落在下方。 */
  placement: 'up' | 'down'
}

/** 锚点子元素可被注入的事件/引用属性（``cloneElement`` 用，避免额外 DOM 包裹）。 */
interface AnchorProps {
  ref?: Ref<HTMLElement>
  onMouseEnter?: (e: unknown) => void
  onMouseLeave?: (e: unknown) => void
  onFocus?: (e: unknown) => void
  onBlur?: (e: unknown) => void
  'aria-describedby'?: string
}

const GAP = 8
const EDGE = 8

// 操作按钮渲染在 Portal 里。只衔接两端，卡内和离开后的顺序交给浏览器。
function navigateTip(event: KeyboardEvent, anchor: HTMLElement, card: HTMLElement) {
  if (event.key !== 'Tab' || event.defaultPrevented || event.ctrlKey || event.altKey || event.metaKey) return
  const focused = document.activeElement
  if (focused !== anchor && !card.contains(focused)) return
  const items = card.querySelectorAll<HTMLElement>('button:enabled:not([tabindex="-1"]), a[href]:not([tabindex="-1"])')
  if (!items.length) return
  if (!event.shiftKey && focused === anchor) {
    event.preventDefault()
    items[0].focus()
  } else if (event.shiftKey && focused === items[0]) {
    event.preventDefault()
    anchor.focus({ preventScroll: true })
  } else if (!event.shiftKey && focused === items[items.length - 1]) {
    // 让本次原生 Tab 从锚点继续到下一个操作。
    anchor.focus({ preventScroll: true })
  }
}

/**
 * 通用悬浮卡（hover / focus 触发的富文本浮层）。
 *
 * 定位范式与 :func:`Select` 一致：内容经 ``createPortal`` 挂到 ``document.body`` 并按
 * 锚点矩形 ``fixed`` 定位，故不受祖先 ``overflow`` 裁剪；默认贴在锚点上方，上方空间不足时
 * 下落，水平方向按视口边缘夹取避免溢出。锚点经 ``cloneElement`` 注入引用与事件、**不额外
 * 包裹 DOM**（可直接套在 flex 子项等布局敏感元素上）。样式仅取 ``theme.css`` 语义 token，
 * 明暗主题自动跟随；入场动效复用 ``select-pop-in``，``prefers-reduced-motion`` 由 CSS 兜底。
 * 默认纯展示；interactive 模式允许移入操作，并提供 150ms 离开缓冲。
 *
 * Parameters
 * ----------
 * content : ReactNode
 *     悬浮卡内容，任意富文本节点（本组件不预设结构，故为「通用」）。
 * children : ReactElement
 *     锚点元素，须为单个可接收 ``ref`` 的元素（如 ``span`` / ``div``）。
 * delay : number, default 140
 *     指针进入到显示的延迟（毫秒），抑制掠过时的闪烁；键盘聚焦同样走此延迟。
 * arrow : boolean, default false
 *     是否画一个指向锚点中心的小箭头（卡与「这一段」的连线感）；箭头随水平夹取偏移
 *     实时对准锚点中心，而非卡片中心。
 */
export function Tooltip({
  content,
  children,
  delay = 140,
  placement,
  arrow = false,
  interactive = false,
  initiallyHovered = false,
  track = false,
  open: controlledOpen,
}: {
  content: ReactNode
  children: ReactElement
  delay?: number
  placement?: TipPos['placement']
  arrow?: boolean
  /** 允许进入浮层操作，离开后延迟关闭。 */
  interactive?: boolean
  /** 溢出时才挂载的提示，首次进入事件已由文本槽接收。 */
  initiallyHovered?: boolean
  /** 时间轨道提示限制在轨道宽度内，键盘即时显示，离开时淡出。 */
  track?: boolean
  /** 显式控制显示，用于无需悬停即可出现的字段校验提示。 */
  open?: boolean
}): ReactElement {
  const id = useId()
  const anchorRef = useRef<HTMLElement | null>(null)
  const cardRef = useRef<HTMLDivElement>(null)
  const timer = useRef<number | undefined>(undefined)
  const [hover, setHover] = useState<'closed' | 'pending' | 'open'>('closed')
  const [leaving, setLeaving] = useState(false)
  const open = controlledOpen ?? (hover === 'open')
  const active = hover !== 'closed'
  const [pos, setPos] = useState<TipPos | null>(null)
  const [dx, setDx] = useState(0)
  /** 箭头相对卡片左缘的水平位置（px），始终对准锚点中心并留边不脱卡。 */
  const [caretLeft, setCaretLeft] = useState(0)

  /** 优先沿用指定方向，余量不足时翻到空间更大的一侧。 */
  const place = useCallback(() => {
    const el = anchorRef.current
    if (!el) return
    if (!el.getClientRects().length) { setPos(null); return }
    const r = el.getBoundingClientRect()
    const height = cardRef.current?.offsetHeight ?? 0
    const above = r.top - GAP - EDGE
    const below = window.innerHeight - r.bottom - GAP - EDGE
    const up = placement === 'down'
      ? below < height && above > below
      : above >= height || above >= below
    const preferredTop = up ? r.top - GAP - height : r.bottom + GAP
    const top = Math.max(EDGE, Math.min(preferredTop, window.innerHeight - height - EDGE))
    setPos({ centerX: r.left + r.width / 2, top, placement: up ? 'up' : 'down' })
  }, [placement])

  const show = useCallback((immediate = false) => {
    setLeaving(false)
    window.clearTimeout(timer.current)
    if (open || controlledOpen === false) return
    const reveal = () => {
      place()
      setDx(0)
      setHover('open')
    }
    if (immediate) reveal()
    else {
      setHover('pending')
      timer.current = window.setTimeout(reveal, delay)
    }
  }, [delay, place, open, controlledOpen])

  const dismiss = useCallback(() => {
    if (interactive && cardRef.current?.contains(document.activeElement)) {
      anchorRef.current?.focus({ preventScroll: true })
    }
    window.clearTimeout(timer.current)
    setHover('closed')
  }, [interactive])

  const hide = useCallback(() => {
    window.clearTimeout(timer.current)
    if (!open) setHover('closed')
    else if (interactive) {
      timer.current = window.setTimeout(() => {
        // 鼠标掠过不能打断键盘操作。鼠标点击后移开则收起，并保留列表中的焦点位置。
        if (!cardRef.current?.querySelector(':focus-visible')) dismiss()
      }, 150)
    } else if (track && cardRef.current && !window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
      setLeaving(true)
      timer.current = window.setTimeout(() => setHover('closed'), 90)
    } else setHover('closed')
  }, [interactive, track, open, dismiss])

  const showInitial = useEffectEvent(() => show())
  useEffect(() => {
    if (initiallyHovered) showInitial()
    return () => window.clearTimeout(timer.current)
  }, [initiallyHovered])

  // 等待显示期间也要响应 Esc 和滚动裁剪，避免锚点离开工作区后又弹出详情。
  useLayoutEffect(() => {
    const anchor = anchorRef.current
    if (!active || !anchor) return
    const keydown = (event: KeyboardEvent) => {
      const card = cardRef.current
      if (event.key === 'Escape') {
        if (interactive && card?.contains(document.activeElement)) {
          event.preventDefault()
          event.stopPropagation()
        }
        dismiss()
      } else if (interactive && card) navigateTip(event, anchor, card)
    }
    const observer = new IntersectionObserver(entries => {
      if (!entries.at(-1)?.isIntersecting) dismiss()
    })
    observer.observe(anchor)
    document.addEventListener('keydown', keydown, true)
    return () => {
      observer.disconnect()
      document.removeEventListener('keydown', keydown, true)
    }
  }, [active, interactive, dismiss])

  // 受控提示可能先打开再挂载卡片。锚点移动、文字换行和异步内容变化都需重新定位。
  const mounted = open && pos !== null
  useLayoutEffect(() => {
    if (!open) return
    place()
    const on = () => place()
    window.addEventListener('scroll', on, true)
    window.addEventListener('resize', on)
    const observer = new ResizeObserver(on)
    if (anchorRef.current) observer.observe(anchorRef.current)
    if (cardRef.current) observer.observe(cardRef.current)
    return () => {
      window.removeEventListener('scroll', on, true)
      window.removeEventListener('resize', on)
      observer.disconnect()
    }
  }, [open, mounted, place])

  // 卡片渲染后按实测宽度做水平夹取，越界则整体回推入视口。
  useLayoutEffect(() => {
    if (!open || !pos) return
    const card = cardRef.current
    if (!card) return
    const w = card.offsetWidth
    const half = w / 2
    const leftEdge = pos.centerX - half
    const rightEdge = pos.centerX + half
    let shift = 0
    const bounds = track ? anchorRef.current?.parentElement?.getBoundingClientRect() : undefined
    const min = Math.max(EDGE, bounds?.left ?? EDGE)
    const max = Math.min(window.innerWidth - EDGE, bounds?.right ?? window.innerWidth)
    if (leftEdge < min) shift = min - leftEdge
    else if (rightEdge > max) shift = Math.max(min - leftEdge, max - rightEdge)
    if (shift !== dx) setDx(shift)
    // 箭头对准锚点中心（= 卡中心 - 夹取偏移），并留 12px 边避免脱出卡角。
    const caret = Math.max(12, Math.min(w - 12, half - shift))
    if (caret !== caretLeft) setCaretLeft(caret)
  }, [open, pos, dx, caretLeft, content, track])

  const props = children.props as AnchorProps
  const anchor = cloneElement(children, {
    ref: (node: HTMLElement | null) => {
      anchorRef.current = node
      const r = props.ref
      if (typeof r === 'function') r(node)
      else if (r) (r as { current: HTMLElement | null }).current = node
    },
    onMouseEnter: (e: unknown) => {
      props.onMouseEnter?.(e)
      show()
    },
    onMouseLeave: (e: unknown) => {
      props.onMouseLeave?.(e)
      hide()
    },
    onFocus: (e: unknown) => {
      props.onFocus?.(e)
      show(track)
    },
    onBlur: (e: unknown) => {
      props.onBlur?.(e)
      hide()
    },
    'aria-describedby': [props['aria-describedby'], open ? id : undefined].filter(Boolean).join(' ') || undefined,
  } as Partial<AnchorProps>)

  return (
    <>
      {anchor}
      {open &&
        pos &&
        createPortal(
          <div
            className={`${interactive ? 'pointer-events-auto' : 'pointer-events-none'} fixed z-[60] w-max max-w-[min(320px,90vw)]`}
            onMouseEnter={() => window.clearTimeout(timer.current)}
            onMouseLeave={hide}
            onFocus={() => window.clearTimeout(timer.current)}
            onBlur={(event) => {
              if (!event.currentTarget.contains(event.relatedTarget)) hide()
            }}
            onClick={interactive ? (event) => event.stopPropagation() : undefined}
            style={{
              left: pos.centerX,
              transform: `translateX(calc(-50% + ${dx}px))`,
              top: pos.top,
            }}
          >
            <div
              ref={cardRef}
              id={id}
              role={interactive ? "group" : "tooltip"}
              className={`${track ? 'track-tooltip' : 'select-pop-in'} relative max-w-[min(320px,90vw)] rounded-xl border border-line bg-popover px-3 py-2 text-[13.5px] leading-relaxed shadow-popover`}
              data-leaving={track && leaving || undefined}
            >
              {content}
              {arrow && (
                <span
                  aria-hidden
                  className={`absolute h-2.5 w-2.5 rotate-45 bg-popover ${
                    pos.placement === 'up'
                      ? '-bottom-[5px] border-r border-b border-line'
                      : '-top-[5px] border-l border-t border-line'
                  }`}
                  style={{ left: caretLeft, marginLeft: -5 }}
                />
              )}
            </div>
          </div>,
          popupHost(anchorRef.current),
        )}
    </>
  )
}
