import { createContext, useLayoutEffect, useRef, useState } from 'react'

/** 已有弹窗中的错误就地展开，避免叠加第二个焦点陷阱。 */
export const ModalContentContext = createContext(false)

/** 浮层挂在所属弹窗内以保留焦点顺序，同时避开正文滚动区的裁切。 */
export function popupHost(anchor: HTMLElement | null) {
  return anchor?.closest(':popover-open, dialog[open], [data-centered-modal]') ?? document.body
}

const openModals: HTMLDivElement[] = []

function updateModalInteraction() {
  for (const modal of openModals) modal.inert = modal !== openModals.at(-1)
}

export function topModal() {
  return openModals.at(-1)
}

/** 确认框和普通弹窗共用层级。仅顶层响应键盘事件，关闭时先恢复下层的交互能力。 */
export function useModalLayer(open: boolean) {
  const [host] = useState(() => document.createElement('div'))
  const previousFocus = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => () => host.remove(), [host])
  useLayoutEffect(() => {
    if (!open) return
    // 从即将收起的抽屉打开设置时，返回到抽屉入口，避免聚焦已隐藏的链接。
    const active = document.activeElement as HTMLElement | null
    const returnId = active?.closest<HTMLElement>('[data-return-focus]')?.dataset.returnFocus
    previousFocus.current = (returnId && document.getElementById(returnId)) || active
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
  return { host, previousFocus }
}

/** 让正、反向 Tab 在当前面板的可交互元素之间循环。 */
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
