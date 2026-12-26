/** 以绩效工具栏或费率输入组为基准，随换行、缩放和滚动重新放置原生弹层。 */
export function anchorPerformancePanel(trigger: HTMLButtonElement | null) {
  const panel = trigger?.popoverTargetElement
  const group = trigger?.closest('[role="group"]')
  if (!trigger || !(panel instanceof HTMLElement) || !group) return

  const place = () => {
    if (!panel.matches(':popover-open')) return
    const box = group.getBoundingClientRect()
    const right = panel.role === 'menu' ? box.right : trigger.getBoundingClientRect().right
    const { offsetWidth: width, offsetHeight: height } = panel
    const above = box.top - height - 6
    const below = box.bottom + 6
    const top = below + height > window.innerHeight - 8 && above >= 8 ? above : below
    panel.style.left = Math.max(8, Math.min(right - width, window.innerWidth - width - 8)) + 'px'
    panel.style.top = Math.max(8, Math.min(top, window.innerHeight - height - 8)) + 'px'
  }
  const scroll = (event: Event) => {
    if (event.target instanceof Element && event.target.contains(trigger)) place()
  }
  const observer = new ResizeObserver(place)
  observer.observe(panel)
  observer.observe(group)
  window.addEventListener('resize', place)
  window.addEventListener('scroll', scroll, true)
  return () => {
    observer.disconnect()
    window.removeEventListener('resize', place)
    window.removeEventListener('scroll', scroll, true)
  }
}
