import { createContext, useLayoutEffect, useRef, useState } from 'react'

const openModals: HTMLDivElement[] = []

export function topModal() {
  return openModals.at(-1)
}

/** 弹窗与移动导航都只在当前可见的控件之间循环焦点。 */
export function trapTab(event: KeyboardEvent, panel: HTMLElement | null) {
  if (event.key !== 'Tab') return
  const items = [...(panel?.querySelectorAll<HTMLElement>('button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])') ?? [])]
    .filter((item) => item.tabIndex >= 0 && !item.closest('[inert]') && item.getClientRects().length > 0)
  const first = items[0], last = items.at(-1)
  if (!first) { event.preventDefault(); panel?.focus(); return }
  const outside = !panel?.contains(document.activeElement) || document.activeElement === panel
  if (event.shiftKey && (outside || document.activeElement === first)) { event.preventDefault(); last?.focus() }
  else if (!event.shiftKey && (outside || document.activeElement === last)) { event.preventDefault(); first.focus() }
}

function updateModalInteraction() {
  const shell = document.querySelector<HTMLElement>('[data-app-shell]')
  if (shell) shell.inert = openModals.length > 0
  for (const modal of openModals) modal.inert = modal !== topModal()
}

/** 遮罩和面板按打开顺序一起叠放。仅栈顶接收指针和键盘操作。 */
export function useModalHost(open: boolean) {
  const [host] = useState(() => typeof document === 'undefined' ? null : document.createElement('div'))
  const previousFocus = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => () => host?.remove(), [host])
  useLayoutEffect(() => {
    if (!open || !host) return
    previousFocus.current = document.activeElement as HTMLElement | null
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
  return { host, previousFocus }
}

/** 已有弹窗中的错误就地展开，避免叠加第二个焦点陷阱。 */
export const ModalContentContext = createContext(false)

/** 浮层随所属弹窗或工作区一起受焦点和层级约束，同时避开正文滚动区的裁切。 */
export function popupHost(anchor: HTMLElement | null) {
  return anchor?.closest(':popover-open, dialog[open], [data-centered-modal], [data-workspace-popups]') ?? document.body
}
