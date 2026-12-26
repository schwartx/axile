/** 只在打开期间跟踪锚点、视口和内容尺寸。左侧子菜单贴住触发项，便于鼠标横移。 */
export function trackPanel(anchor: Element, panel: HTMLElement, placement: 'below' | 'match-width' | 'left' | 'wheel') {
  const viewport = window.visualViewport
  const place = () => {
    const box = anchor.getBoundingClientRect()
    const left = (viewport?.offsetLeft ?? 0) + 8
    const top = (viewport?.offsetTop ?? 0) + 8
    const right = left + (viewport?.width ?? window.innerWidth) - 16
    const bottom = top + (viewport?.height ?? window.innerHeight) - 16
    const above = box.top - top - 6
    const below = bottom - box.bottom - 6
    if (placement === 'match-width') panel.style.width = `${box.width}px`
    panel.style.maxWidth = `${right - left}px`
    const side = placement === 'left'
    // 时分选择器内部独立滚动，优先留出当前值和两侧候选，极矮窗口允许覆盖锚点。
    const wheel = placement === 'wheel'
    const available = Math.min(bottom - top, Math.max(152, above, below))
    if (wheel) panel.style.setProperty('--wheel-space', `${available}px`)
    const flip = !side && below < panel.scrollHeight + 2 && above > below
    const height = wheel ? available : side ? bottom - top : Math.min(bottom - top, Math.max(64, flip ? above : below))
    const x = Math.max(left, Math.min(side ? box.left : box.right, right) - panel.offsetWidth)
    const visibleHeight = Math.min(height, panel.scrollHeight + 2)
    const y = side ? box.top : flip ? box.top - 6 - visibleHeight : box.bottom + 6
    panel.style.left = `${x}px`
    panel.style.top = `${Math.max(top, Math.min(y, bottom - visibleHeight))}px`
    panel.style.maxHeight = `${height}px`
  }
  const observer = new ResizeObserver(() => {
    place()
    // 视口缩小后，焦点本身没有变化，浏览器不会自动把它滚回菜单内。
    const active = document.activeElement
    if (active instanceof HTMLElement && active.closest('[popover], [role="menu"]') === panel) {
      const item = active.getBoundingClientRect()
      const bounds = panel.getBoundingClientRect()
      if (item.bottom > bounds.bottom) panel.scrollTop += Math.ceil(item.bottom - bounds.bottom) + 4
      else if (item.top < bounds.top) panel.scrollTop -= Math.ceil(bounds.top - item.top) + 4
    }
  })
  place()
  observer.observe(anchor)
  observer.observe(panel)
  window.addEventListener('resize', place)
  window.addEventListener('scroll', place, true)
  viewport?.addEventListener('resize', place)
  viewport?.addEventListener('scroll', place)
  return () => {
    observer.disconnect()
    window.removeEventListener('resize', place)
    window.removeEventListener('scroll', place, true)
    viewport?.removeEventListener('resize', place)
    viewport?.removeEventListener('scroll', place)
  }
}

export function anchorPanel(trigger: HTMLButtonElement | null) {
  const panel = trigger?.popoverTargetElement
  if (!trigger || !(panel instanceof HTMLElement)) return
  const menu = panel.getAttribute('role') === 'menu'
  const anchor = menu ? trigger.closest('[role="group"]') ?? trigger : trigger
  let stop: (() => void) | undefined
  const toggle = (event: ToggleEvent) => {
    stop?.()
    stop = event.newState === 'open' ? trackPanel(anchor, panel, menu ? 'match-width' : 'below') : undefined
  }
  panel.addEventListener('beforetoggle', toggle)
  return () => {
    panel.removeEventListener('beforetoggle', toggle)
    stop?.()
  }
}
