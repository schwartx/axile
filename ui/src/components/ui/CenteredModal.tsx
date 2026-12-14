import { X } from 'lucide-react'
import { ModalContentContext } from '@/components/ui/modalContext'
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react'
import { createPortal } from 'react-dom'

const openModals: HTMLDivElement[] = []

function updateModalInteraction() {
  for (const modal of openModals) modal.inert = modal !== openModals.at(-1)
}

/** 居中弹窗共用外壳：遮罩、开关过渡、标题、关闭图标与焦点管理。 */
export function CenteredModal({ open: requestedOpen, title, titleSuffix, subtitle, headerActions, ariaLabel, onClose, closeDisabled = false, restoreFocus = true, initialFocusRef, widthClassName = 'w-[480px]', scrollBody = true, bodyPadding = true, compactHeader = false, fadeOnly = false, footer, children }: {
  open: boolean
  title?: string
  titleSuffix?: ReactNode
  headerActions?: ReactNode
  subtitle?: ReactNode
  ariaLabel?: string
  onClose: () => void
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
  const [exiting, setExiting] = useState(false)
  if (!requestedOpen && exiting) setExiting(false)
  const open = requestedOpen && !exiting
  const handlers = useRef({ onClose, closeDisabled })
  useLayoutEffect(() => { handlers.current = { onClose, closeDisabled } }, [onClose, closeDisabled])
  const [host] = useState(() => document.createElement('div'))
  const [present, setPresent] = useState(open)
  const layerRef = useRef<HTMLDivElement>(null)
  const previousFocus = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => () => host.remove(), [host])
  useLayoutEffect(() => {
    if (!open) return
    previousFocus.current = document.activeElement as HTMLElement | null
    // 遮罩和面板组成同一个堆叠层，按打开顺序放到最前面。
    host.className = 'relative z-[36]'
    document.body.append(host)
    openModals.push(host)
    updateModalInteraction()
    return () => {
      openModals.splice(openModals.indexOf(host), 1)
      host.inert = true
      updateModalInteraction()
    }
  }, [host, open])
  useLayoutEffect(() => {
    if (open) { setPresent(true); return }
    if (fadeOnly) {
      let closing = true
      const frame = requestAnimationFrame(() => {
        const transitions = layerRef.current?.getAnimations() ?? []
        void Promise.allSettled(transitions.map(animation => animation.finished)).then(() => {
          if (!closing) return
          setPresent(false)
          if (exiting) handlers.current.onClose()
        })
      })
      return () => { closing = false; cancelAnimationFrame(frame) }
    }
    const timer = window.setTimeout(() => setPresent(false), 150)
    return () => window.clearTimeout(timer)
  }, [open, fadeOnly, exiting])
  const panelRef = useRef<HTMLDivElement>(null)
  const close = useCallback(() => {
    if (handlers.current.closeDisabled) return
    if (fadeOnly) setExiting(true)
    else handlers.current.onClose()
  }, [fadeOnly])
  useEffect(() => {
    if (!open) return
    const previous = previousFocus.current
    const panel = panelRef.current
    const focusInside = () => {
      if (openModals.at(-1) !== host || !panel) return
      const target = initialFocusRef?.current ?? panel
      if (!panel.contains(document.activeElement) || (document.activeElement === panel && target !== panel)) {
        target.focus({ preventScroll: true })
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
      if (event.defaultPrevented || openModals.at(-1) !== host) return
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        close()
        return
      }
      if (event.key !== 'Tab') return
      const panel = panelRef.current
      const items = [...(panel?.querySelectorAll<HTMLElement>('button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])') ?? [])]
        .filter((item) => item.tabIndex >= 0 && !item.closest('[inert]') && item.getClientRects().length > 0)
      const first = items[0], last = items.at(-1)
      if (!first) { event.preventDefault(); panel?.focus(); return }
      const outside = !panel?.contains(document.activeElement) || document.activeElement === panel
      if (event.shiftKey && (outside || document.activeElement === first)) { event.preventDefault(); last?.focus() }
      else if (!event.shiftKey && (outside || document.activeElement === last)) { event.preventDefault(); first.focus() }
    }
    document.addEventListener('keydown', keydown)
    return () => {
      window.cancelAnimationFrame(focusFrame)
      panel?.removeEventListener('transitionend', afterTransition)
      document.removeEventListener('keydown', keydown)
      const top = openModals.at(-1)
      if (restoreFocus && (!top || top === host || top.contains(previous))) previous?.focus({ preventScroll: true })
      else if (!restoreFocus) previous?.blur()
    }
  }, [host, open, restoreFocus, initialFocusRef, close])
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
        className={`relative flex max-h-[90dvh] ${widthClassName} max-w-[calc(100vw-1rem)] flex-col rounded-2xl border border-line bg-dialog text-ink-1 shadow-popover outline-none transition-[opacity,top,visibility] duration-150 motion-reduce:transition-none sm:max-w-[92vw] ${open ? 'pointer-events-auto visible top-0 opacity-100' : 'invisible top-1 opacity-0'}`}
      >
        <div className={`flex shrink-0 items-center justify-between gap-3 border-b border-line px-4 sm:px-5 ${compactHeader ? 'py-1' : 'py-2.5'}`}>
          {(title || titleSuffix || subtitle) && <div className="min-w-0">
            {(title || titleSuffix) && <h2 id={titleId} className="text-base font-semibold leading-6 wrap-anywhere">{title}{titleSuffix}</h2>}
            {subtitle && <div className="mt-0.5 text-sm leading-5 text-ink-2">{subtitle}</div>}
          </div>}
          {headerActions && <div className="ml-auto flex shrink-0 items-center">{headerActions}</div>}
          <button type="button" className={`grid size-8 shrink-0 place-items-center rounded-lg text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45 ${headerActions ? '' : 'ml-auto'}`} onClick={close} disabled={closeDisabled} aria-label="关闭"><X size={18} aria-hidden="true" /></button>
        </div>
        <div className={`min-h-0 flex-1 ${bodyPadding ? 'px-4 pt-4 pb-2 sm:px-5' : ''} ${scrollBody ? 'overflow-y-auto overscroll-contain' : 'flex flex-col overflow-hidden'}`}>{present && children}</div>
        {present && footer && <div className="shrink-0">{footer}</div>}
      </div>
    </div>
  </div></ModalContentContext.Provider>, host)
}
