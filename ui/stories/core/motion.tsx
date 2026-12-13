import { useEffect, useLayoutEffect, useState } from 'react'
import { isCurrentTabClick } from '@/lib/navigationPreparation'
import { withViewTransition } from '@/lib/viewTransition'
import { Playback } from './controls'

export const range = (n: number) => Array.from({ length: n }, (_, i) => i)

type Spot = { x: number; y: number; state: string }
export type Scene = {
  compact?: boolean
  title: string
  note: string
  map: (i: number) => Spot
  drawing: React.ReactNode
}
export const lot = (x: number, y: number, state = 'pending') => ({ x, y, state })
export const stack = (x: number, y: number, n: number) =>
  range(n).map((i) => <use key={i} href="#tile" x={x} y={y - i * 7} className="other-lot" />)

function ease(t: number) {
  return t * t * (3 - 2 * t)
}

// 以正文可见区域的中线为中心，给每次交接留出约四分之三屏。
function readPosition(sections: HTMLElement[], top: number) {
  const height = innerHeight - top
  const center = top + height / 2
  let position = 0
  for (let i = 1; i < sections.length; i++) {
    const t = (center - sections[i].getBoundingClientRect().top) / (height * 0.76) + 0.5
    if (t <= 0) break
    position = i - 1 + ease(Math.min(1, t))
  }
  return position
}

export function useReadingPosition() {
  const [position, setPosition] = useState(0)
  useLayoutEffect(() => {
    const sections = Array.from(document.querySelectorAll<HTMLElement>('.copy > section'))
    const header = document.querySelector<HTMLElement>('.journey > header')!
    const reduce = matchMedia('(prefers-reduced-motion: reduce)')
    // 正文按需加载，浏览器首次处理锚点时章节可能还没有挂载。
    sections.find((section) => '#' + section.id === location.hash)?.scrollIntoView({ behavior: 'instant' })
    let shown = readPosition(sections, header.offsetHeight)
    let frame = 0
    let last = 0
    let trip: { from: number; to: number; y: number; start: number; duration: number } | undefined

    function display(value: number) {
      shown = value
      setPosition(value)
    }
    function sync() {
      if (!frame) frame = requestAnimationFrame(update)
    }
    function update(now: number) {
      frame = 0
      if (trip) {
        // 导航时正文和图解共用时间轴，避免两次缓动把薄片移动挤到中间几帧。
        const { from, to, y, start, duration } = trip
        const t = ease(Math.min(1, Math.max(0, (now - start) / duration)))
        const end = scrollY + sections[to].getBoundingClientRect().top - header.offsetHeight
        window.scrollTo({ top: y + (end - y) * t, behavior: 'instant' })
        display(t === 1 ? to : from + (to - from) * t)
        if (t === 1) trip = undefined
        else sync()
      } else {
        // 手动滚动只平滑主图，约 200ms 追上一次整节变化。按时间计算以适应高刷屏。
        const target = readPosition(sections, header.offsetHeight)
        const dt = last ? now - last : 16
        if (reduce.matches) display(Math.round(target))
        else if (Math.abs(target - shown) < 0.01) display(target)
        else {
          display(target + (shown - target) * Math.exp(-dt / 45))
          sync()
        }
      }
      last = frame ? now : 0
    }
    function interrupt() {
      trip = undefined
      sync()
    }
    function navigate(event: MouseEvent) {
      const link =
        event.target instanceof Element && event.target.closest<HTMLAnchorElement>('a.story-link[href^="#"]')
      if (!link || !isCurrentTabClick(event, link.target)) return
      const to = sections.findIndex((section) => '#' + section.id === link.hash)
      if (to < 0) return
      event.preventDefault()
      if (location.hash !== link.hash) history.pushState(null, '', link.hash)
      const distance = Math.abs(to - Math.round(shown))
      if (reduce.matches || distance > 3) {
        trip = undefined
        const jump = () => {
          sections[to].scrollIntoView({ behavior: 'instant' })
          display(to)
        }
        if (reduce.matches) jump()
        else withViewTransition(jump, 'story-jump')
        return
      }
      const duration = [450, 1400, 1600, 1800][distance]
      trip = { from: shown, to, y: scrollY, start: performance.now(), duration }
      sync()
    }

    const events = new AbortController()
    const options = { signal: events.signal, passive: true }
    document.addEventListener('click', navigate, { signal: events.signal })
    window.addEventListener('scroll', sync, options)
    for (const type of ['wheel', 'pointerdown', 'touchstart', 'keydown', 'popstate', 'resize']) {
      window.addEventListener(type, interrupt, options)
    }
    reduce.addEventListener('change', interrupt, options)
    const observer = new ResizeObserver(sync)
    sections.forEach((section) => observer.observe(section))
    display(reduce.matches ? Math.round(shown) : shown)
    return () => {
      cancelAnimationFrame(frame)
      events.abort()
      observer.disconnect()
    }
  }, [])
  return position
}

export function useFrames(last: number, start = 0, active = true) {
  const [step, go] = useState(start)
  const [playing, play] = useState(false)
  function seek(i: number) {
    play(false)
    go(i)
  }
  useEffect(() => {
    if (!playing || !active) return
    const timer = setTimeout(() => {
      if (step >= last) play(false)
      else go(step + 1)
    }, 1450)
    return () => clearTimeout(timer)
  }, [step, playing, last, active])
  const controls = (
    <Playback
      label={step === last ? '重播' : '播放'}
      playing={playing}
      reset={() => seek(0)}
      toggle={() => {
        if (step >= last) go(0)
        play(!playing)
      }}
    />
  )
  return { step, seek, controls }
}
