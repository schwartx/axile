import { X } from 'lucide-react'
import { ModalContentContext, useModalLayer, topModal, trapTab } from '@/components/ui/modalContext'
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react'
import { createPortal } from 'react-dom'

/** 居中弹窗共用外壳：遮罩、开关过渡、标题、关闭图标与焦点管理。 */
export function CenteredModal({ open, title, titleSuffix, subtitle, headerActions, ariaLabel, onClose, onEscape, closeDisabled = false, restoreFocus = true, initialFocusRef, widthClassName = 'w-[480px]', scrollBody = true, bodyPadding = true, compactHeader = false, fadeOnly = false, footer, children }: {
  open: boolean
  title?: string
  titleSuffix?: ReactNode
  headerActions?: ReactNode
  subtitle?: ReactNode
  ariaLabel?: string
  onClose: () => void
  /** 有内层确认时，Esc 先退回弹窗正文。 */
  onEscape?: () => void
  closeDisabled?: boolean
  /** 调用方按打开方式决定是否恢复入口焦点，不由关闭时的按键推断。 */
  restoreFocus?: boolean
  initialFocusRef?: RefObject<HTMLElement | null>
  widthClassName?: string
  /** 内部已有滚动区域时关闭正文滚动，避免嵌套滚动条。 */
  scrollBody?: boolean
  compactHeader?: boolean
  bodyPadding?: boolean
  fadeOnly?: boolean
  footer?: ReactNode
  children: ReactNode
}) {
  const titleId = useId()
  const handlers = useRef({ onClose, onEscape, closeDisabled })
  useLayoutEffect(() => { handlers.current = { onClose, onEscape, closeDisabled } }, [onClose, onEscape, closeDisabled])
  const { host, previousFocus } = useModalLayer(open)
  const [present, setPresent] = useState(open)
  const layerRef = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    if (open) { setPresent(true); return }
    if (fadeOnly) {
      let closing = true
      const frame = requestAnimationFrame(() => {
        const transitions = layerRef.current?.getAnimations() ?? []
        void Promise.allSettled(transitions.map(animation => animation.finished)).then(() => {
          if (closing) setPresent(false)
        })
      })
      return () => { closing = false; cancelAnimationFrame(frame) }
    }
    const timer = window.setTimeout(() => setPresent(false), 150)
    return () => window.clearTimeout(timer)
  }, [open, fadeOnly])
  const panelRef = useRef<HTMLDivElement>(null)
  const headerRef = useRef<HTMLDivElement>(null)
  const footerRef = useRef<HTMLDivElement>(null)
  const hasFooter = Boolean(footer)
  const [scrollPanel, setScrollPanel] = useState(false)

  // 至少给正文留出一行标签和一个控件。副标题和底栏换行后空间不够时改为整窗滚动。
  useLayoutEffect(() => {
    const panel = panelRef.current
    const header = headerRef.current
    const actions = footerRef.current
    if (!open || !present || !scrollBody || !panel || !header) return
    const update = () => {
      const short = panel.clientHeight - header.offsetHeight - (actions?.offsetHeight ?? 0) < 96
      if (short !== scrollPanel) {
        setScrollPanel(short)
        return
      }
      const active = document.activeElement
      if (active && active !== panel && panel.contains(active) && topModal() === host) {
        active.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' })
      }
    }
    update()
    const observer = new ResizeObserver(update)
    observer.observe(panel)
    observer.observe(header)
    if (actions) observer.observe(actions)
    return () => observer.disconnect()
  }, [open, present, host, scrollBody, scrollPanel, hasFooter])

  const frameScroll = scrollBody && scrollPanel ? 'overflow-y-auto overscroll-contain' : ''
  const bodyScroll = !scrollBody ? 'flex flex-col flex-1 overflow-hidden'
    : scrollPanel ? 'flex-none' : 'flex-1 overflow-y-auto overscroll-contain'
  const close = useCallback(() => {
    // 关闭时就交还路由；退场动画只能清理本层，不能回退后来打开的页面。
    if (!handlers.current.closeDisabled) handlers.current.onClose()
  }, [])
  useEffect(() => {
    if (!open) return
    const previous = previousFocus.current
    const panel = panelRef.current
    const focusInside = () => {
      if (topModal() !== host || !panel) return
      const target = initialFocusRef?.current ?? panel
      if (!panel.contains(document.activeElement) || (document.activeElement === panel && target !== panel)) {
        target.focus({ preventScroll: target === panel })
      }
    }
    focusInside()
    // visibility 过渡的首帧可能拒绝 focus；下一帧补入，但不打断已进入弹窗的操作。
    const focusFrame = window.requestAnimationFrame(focusInside)
    const afterTransition = (event: TransitionEvent) => {
      if (event.target === panel) focusInside()
    }
    panel?.addEventListener('transitionend', afterTransition)
    const keydown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || topModal() !== host) return
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        const { onEscape, closeDisabled } = handlers.current
        if (!closeDisabled && onEscape) onEscape()
        else close()
        return
      }
      trapTab(event, panelRef.current)
    }
    document.addEventListener('keydown', keydown)
    return () => {
      window.cancelAnimationFrame(focusFrame)
      panel?.removeEventListener('transitionend', afterTransition)
      document.removeEventListener('keydown', keydown)
      const top = topModal()
      if (restoreFocus && (!top || top === host || top.contains(previous))) previous?.focus({ preventScroll: true })
      else if (!restoreFocus) previous?.blur()
    }
  }, [host, open, restoreFocus, initialFocusRef, close, previousFocus])
  if (fadeOnly && !open && !present) return null
  return createPortal(<ModalContentContext.Provider value={true}><div ref={layerRef} className={fadeOnly ? 'modal-fade-layer' : undefined} data-open={open} onClick={(event) => event.stopPropagation()}>
    <div
      aria-hidden="true"
      className={`fixed inset-0 z-[35] bg-scrim transition-opacity duration-150 motion-reduce:transition-none ${open ? 'opacity-100' : 'pointer-events-none opacity-0'}`}
      onClick={close}
    />
    <div className="pointer-events-none fixed inset-0 z-[36] grid place-items-center">
      <div
        ref={panelRef}
        data-centered-modal=""
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
        aria-labelledby={ariaLabel ? undefined : titleId}
        aria-hidden={!open}
        inert={!open}
        className={`relative flex max-h-[90dvh] ${frameScroll} ${widthClassName} max-w-[calc(100vw-1rem)] flex-col rounded-2xl border border-line bg-dialog text-ink-1 shadow-popover outline-none transition-[opacity,top,visibility] duration-150 motion-reduce:transition-none sm:max-w-[92vw] ${open ? 'pointer-events-auto visible top-0 opacity-100' : 'invisible top-1 opacity-0'}`}
      >
        <div ref={headerRef} className={`flex shrink-0 items-center justify-between gap-3 border-b border-line px-4 sm:px-5 ${compactHeader ? 'py-1' : 'py-2.5'}`}>
          {(title || titleSuffix || subtitle) && <div className="min-w-0">
            {(title || titleSuffix) && <h2 id={titleId} className="text-base font-semibold leading-6 wrap-anywhere">{title}{titleSuffix}</h2>}
            {subtitle && <div className="mt-0.5 text-sm leading-5 wrap-anywhere text-ink-2">{subtitle}</div>}
          </div>}
          {headerActions && <div className="ml-auto flex shrink-0 items-center">{headerActions}</div>}
          <button type="button" className={`grid size-8 shrink-0 place-items-center rounded-lg text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45 ${headerActions ? '' : 'ml-auto'}`} onClick={close} disabled={closeDisabled} aria-label="关闭"><X size={18} aria-hidden="true" /></button>
        </div>
        <div className={`min-h-0 ${bodyScroll} ${bodyPadding ? 'px-4 pt-4 pb-2 sm:px-5' : ''}`}>{present && children}</div>
        {present && footer && <div ref={footerRef} className="shrink-0">{footer}</div>}
      </div>
    </div>
  </div></ModalContentContext.Provider>, host)
}
