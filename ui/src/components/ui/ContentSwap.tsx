import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'

type Layer = { identity: string; children: ReactNode }

/** 同一内容槽的交接：控件留在槽外，退场内容不可交互，刷新同一视图不重播。
 * 固定滚动视口可关闭高度动画，避免恢复的 scrollTop 被中间高度截断；其他调用保持默认。
 */
export function ContentSwap({ identity, children, animateHeight = true }: Layer & { animateHeight?: boolean }) {
  const slotRef = useRef<HTMLDivElement>(null)
  const contentRef = useRef<HTMLDivElement>(null)
  const previousRef = useRef<HTMLDivElement>(null)
  const [{ current, outgoing }, setLayers] = useState<{ current: Layer; outgoing: Layer | null }>(
    () => ({ current: { identity, children }, outgoing: null }),
  )

  // 同一轮提交就把旧节点移到退场层。等布局副作用再挂载会丢掉局部状态和滚动位置。
  if (current.identity !== identity || current.children !== children) {
    setLayers({ current: { identity, children }, outgoing: current.identity === identity ? outgoing : current })
  }

  useLayoutEffect(() => {
    if (!outgoing) return
    const finish = () => setLayers(layers => layers.outgoing === outgoing ? { ...layers, outgoing: null } : layers)
    const motion = window.matchMedia('(prefers-reduced-motion: reduce)')
    if (motion.matches) {
      finish()
      return
    }
    const slot = slotRef.current!
    const content = contentRef.current!
    const style = getComputedStyle(slot)
    const duration = Number.parseFloat(style.getPropertyValue('--motion-content-swap-ms'))
    const timing = { duration, easing: style.getPropertyValue('--motion-content-swap-ease').trim() }
    // 旧层保持不透明，新层带背景覆盖；两层同时淡化会让交接中段发暗。
    const runs = [
      content.animate([{ opacity: 0 }, { opacity: 1 }], timing),
      ...(animateHeight ? [slot.animate([{ height: `${previousRef.current!.offsetHeight}px` }, { height: `${content.offsetHeight}px` }], timing)] : []),
    ]
    motion.addEventListener('change', finish)
    void Promise.all(runs.map(animation => animation.finished)).then(finish)
      .catch(() => { /* 连续切换或卸载会取消上一段交接。 */ })
    return () => {
      motion.removeEventListener('change', finish)
      runs.forEach(animation => animation.cancel())
    }
  }, [outgoing, animateHeight])

  return <div ref={slotRef} className="content-swap relative min-w-0 overflow-hidden" data-content-swap>
    {outgoing && <div key={outgoing.identity} ref={previousRef} aria-hidden inert className="pointer-events-none absolute inset-x-0 top-0" data-swap-outgoing>{outgoing.children}</div>}
    <div key={identity} ref={contentRef} className="relative min-w-0 bg-surface" data-swap-current>{children}</div>
  </div>
}
