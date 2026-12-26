/** 只记录卡片和入口，历史记录不持有卸载的列表节点。 */
export interface CardPosition {
  id: string
  href: string
  offset: number
  focus: boolean
}

export function cardPosition(main: HTMLElement, event: MouseEvent): CardPosition | undefined {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return
  if (!(event.target instanceof Element)) return
  const card = event.target.closest<HTMLElement>('[data-pin-id]')
  const id = card?.dataset.pinId
  if (!card || !id || event.target.closest('button,input,select,textarea,[role="button"]')) return
  const link = event.target.closest<HTMLAnchorElement>('a[href]') ?? card.querySelector<HTMLAnchorElement>('a[href]')
  if (!link || link.target === '_blank' || link.hasAttribute('download')) return
  return {
    id,
    href: link.href,
    offset: link.getBoundingClientRect().top - main.getBoundingClientRect().top,
    focus: event.detail === 0 || link === document.activeElement,
  }
}

export function restoreCardPosition(main: HTMLElement, saved: CardPosition) {
  // 首屏可能仍是骨架。找到入口后只观察网格重排，直到用户开始操作。
  const controller = new AbortController()
  const { signal } = controller
  let link: HTMLAnchorElement | undefined
  const layout = new ResizeObserver(align)
  const content = new MutationObserver(find)
  const stop = () => {
    controller.abort()
    layout.disconnect()
    content.disconnect()
  }
  function align() {
    if (!link || signal.aborted) return
    if (!main.contains(link) || link.closest('[inert]') || !link.getClientRects().length
      || (document.activeElement !== document.body && document.activeElement !== link)) return stop()
    const box = main.getBoundingClientRect()
    const target = link.getBoundingClientRect()
    const offset = Math.max(0, Math.min(saved.offset, box.height - target.height))
    const delta = target.top - box.top - offset
    if (Math.abs(delta) > 1) main.scrollBy({ top: delta, behavior: 'instant' })
    if (saved.focus && document.activeElement !== link) link.focus({ preventScroll: true })
  }
  function find() {
    const card = main.querySelector<HTMLElement>(`[data-pin-id="${CSS.escape(saved.id)}"]`)
    if (!card?.parentElement) return
    link = Array.from(card.querySelectorAll<HTMLAnchorElement>('a[href]')).find(el => el.href === saved.href)
    if (!link) return
    content.disconnect()
    layout.observe(card.parentElement)
    layout.observe(card)
    align()
  }
  for (const name of ['keydown', 'pointerdown', 'wheel', 'touchstart']) {
    document.addEventListener(name, stop, { capture: true, passive: true, signal })
  }
  document.addEventListener('focusin', event => { if (event.target !== link) stop() }, { capture: true, signal })
  content.observe(main, { childList: true, subtree: true })
  find()
  return stop
}
