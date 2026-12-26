import { startTransition, useEffect, useLayoutEffect, useRef, useState } from 'react'

/** 首批即时显示，滚动到占位区域时优先挂载可见批次，其余逐帧补齐以支持整页查找。 */
export function useRowBatches<T extends HTMLElement>(
  count: number, batchSize: number, sampleRow?: (root: HTMLElement) => Element | null | undefined,
) {
  const firstGap = useRef<T>(null)
  const [ready, setReady] = useState(() => new Set([0]))
  let next = 0
  while (next < count && ready.has(next)) next += batchSize
  if (next >= count) next = -1

  const incomplete = next >= 0
  useLayoutEffect(() => {
    const root = firstGap.current?.parentElement
    if (!root || !incomplete) return
    const sample = sampleRow?.(root)
    if (sample) root.style.setProperty('--record-height', getComputedStyle(sample).height)
    const observer = new IntersectionObserver(entries => {
      for (const { target, isIntersecting } of entries) {
        if (!isIntersecting || !target.isConnected || root.closest('[data-swap-outgoing]')) continue
        const start = Number(target.getAttribute('data-record-gap'))
        observer.unobserve(target)
        setReady(current => current.has(start) ? current : new Set(current).add(start))
      }
    })
    root.querySelectorAll('[data-record-gap]').forEach(gap => observer.observe(gap))
    return () => observer.disconnect()
  }, [count, incomplete, sampleRow])

  useEffect(() => {
    if (next < 0) return
    // 上一批提交后再排下一帧。慢设备上不能让多帧任务累积成一次大提交。
    let frame = 0
    const schedule = () => {
      if (firstGap.current?.closest('[data-swap-outgoing]')) frame = requestAnimationFrame(schedule)
      else startTransition(() => setReady(current => current.has(next) ? current : new Set(current).add(next)))
    }
    frame = requestAnimationFrame(schedule)
    return () => cancelAnimationFrame(frame)
  }, [next])
  return { firstGap, ready, next }
}
