import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'

type Layer = { identity: string; children: ReactNode }

/** 同一内容槽的交接：控件留在槽外，退场内容不可交互，刷新同一视图不重播。
 * 固定滚动视口可关闭高度动画，避免恢复的 scrollTop 被中间高度截断；其他调用保持默认。
 */
export function ContentSwap({ identity, children, animateHeight = true }: { identity: string; children: ReactNode; animateHeight?: boolean }) {
  const slotRef = useRef<HTMLDivElement>(null)
  const contentRef = useRef<HTMLDivElement>(null)
  const outgoingRef = useRef<HTMLDivElement>(null)
  const [shown, setShown] = useState<Layer>({ identity, children })
  const [outgoing, setOutgoing] = useState<Layer | null>(null)

  // 同一次提交中将原层移到退场位置，键随内容走。提交后再挂载旧 children
  // 会重新构建整张表格，且无法保留明细展开状态。
  if (shown.identity !== identity || shown.children !== children) {
    if (shown.identity !== identity) {
      setOutgoing(window.matchMedia('(prefers-reduced-motion: reduce)').matches ? null : shown)
    }
    setShown({ identity, children })
  }

  useLayoutEffect(() => {
    if (!outgoing) return
    const slot = slotRef.current!
    const content = contentRef.current!
    const style = getComputedStyle(slot)
    const duration = Number.parseFloat(style.getPropertyValue('--motion-content-swap-ms'))
    const timing = { duration, easing: style.getPropertyValue('--motion-content-swap-ease').trim() }
    // 旧层保持不透明，新层带背景覆盖；两层同时淡化会让交接中段发暗。
    const runs = [
      content.animate([{ opacity: 0 }, { opacity: 1 }], timing),
      ...(animateHeight ? [slot.animate([{ height: `${outgoingRef.current!.offsetHeight}px` }, { height: `${content.offsetHeight}px` }], timing)] : []),
    ]
    void Promise.all(runs.map(animation => animation.finished)).then(() => {
      setOutgoing(current => current === outgoing ? null : current)
    }).catch(() => { /* 连续切换或卸载会取消上一段交接。 */ })
    return () => runs.forEach(animation => animation.cancel())
  }, [outgoing, animateHeight])

  return <div ref={slotRef} className="content-swap relative min-w-0 overflow-hidden" data-content-swap>
    {outgoing && <div key={outgoing.identity} ref={outgoingRef} aria-hidden inert className="pointer-events-none absolute inset-x-0 top-0" data-swap-outgoing>{outgoing.children}</div>}
    <div key={identity} ref={contentRef} className="relative min-w-0 bg-surface" data-swap-current>{children}</div>
  </div>
}
