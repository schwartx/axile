import { useLayoutEffect, useRef, type ReactNode } from 'react'
import { matchPath, useLocation, useNavigationType, useViewTransitionState } from 'react-router'
import { isCurrentTabClick } from '@/lib/navigationPreparation'

interface CardEntry {
  card: string
  offset: number
  keyboardLink?: string
}

interface Position {
  top: number
  left: number
  entry?: CardEntry
}
const positions = new Map<string, Position>()

function cardOffset(main: HTMLElement, card: HTMLElement) {
  return card.getBoundingClientRect().top - main.getBoundingClientRect().top
}

/** 后退时占位列表可能比原列表短，按卡片相对位置跟随布局，用户一操作就交还滚动权。 */
function restoreCard(main: HTMLElement, entry: CardEntry) {
  // 曲线收回时由交接动画处理滚动和聚焦。
  if (document.querySelector('.performance-curve-flight[data-direction="close"]')) return
  const card = main.querySelector<HTMLElement>(`[data-pin-id="${CSS.escape(entry.card)}"]`)
  const grid = card?.parentElement
  if (!card || !grid) return
  const link = entry.keyboardLink ? card.querySelector<HTMLAnchorElement>(`a[href="${CSS.escape(entry.keyboardLink)}"]`) : null
  if (document.activeElement === document.body) link?.focus({ preventScroll: true })

  const align = () => {
    const delta = cardOffset(main, card) - entry.offset
    // 离开列表期间可能旋转了屏幕，旧偏移不能把入口放到新视口外。
    const viewport = main.getBoundingClientRect()
    const target = link ?? card
    const rect = target.getBoundingClientRect()
    const visible = link ? rect.top - delta >= viewport.top && rect.bottom - delta <= viewport.bottom
      : rect.top - delta < viewport.bottom && rect.bottom - delta > viewport.top
    if (!visible) target.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' })
    else if (Math.abs(delta) >= 1) main.scrollBy({ top: delta, behavior: 'instant' })
  }
  align()
  const loading = () => !!grid.querySelector('[data-card-size="loading"]')
  if (!loading()) return

  const controller = new AbortController()
  let frame = 0
  const stop = () => {
    controller.abort()
    observer.disconnect()
    cancelAnimationFrame(frame)
  }
  const observer = new ResizeObserver(() => {
    if (!card.isConnected) return stop()
    align()
    // 等同帧的卡片高度测量和换行生效后再校正一次。
    if (!loading()) {
      cancelAnimationFrame(frame)
      frame = requestAnimationFrame(() => {
        align()
        frame = requestAnimationFrame(stop)
      })
    }
  })
  observer.observe(grid)
  for (const event of ['pointerdown', 'wheel', 'keydown', 'focusin', 'resize']) {
    window.addEventListener(event, stop, { capture: true, passive: true, signal: controller.signal })
  }
  return stop
}

/** 每个页面拥有独立滚动容器；新页面自然从顶部开始，历史返回恢复原位置。 */
export function RouteWorkspace({ fullBleed, children }: { fullBleed: boolean; children: ReactNode }) {
  const ref = useRef<HTMLElement>(null)
  const location = useLocation()
  const compactTop = ['/', '/portfolios', '/accounts/:id'].some(path => matchPath(path, location.pathname))
  const performancePage = matchPath('/accounts/:id/history', location.pathname)
  const sidePadding = performancePage ? 'pl-4 pr-2 md:pl-5' : 'px-4 md:px-5'
  const topPadding = performancePage ? 'pt-0'
    : compactTop ? 'pt-2' : 'pt-5 has-[.account-page-title]:pt-2'
  const navigation = useNavigationType()
  const transitioning = useViewTransitionState(location.pathname)
  const previousPath = useRef(location.pathname)
  useLayoutEffect(() => {
    const main = ref.current
    if (!main) return
    const changedPage = previousPath.current !== location.pathname
    previousPath.current = location.pathname
    const previous = navigation === 'POP' ? positions.get(location.key) : undefined
    if (previous || changedPage) main.scrollTo({ ...(previous ?? { top: 0, left: 0 }), behavior: 'instant' })
    const stopRestoring = previous?.entry && restoreCard(main, previous.entry)
    const position: Position = previous ?? { top: 0, left: 0 }
    const rememberEntry = (event: MouseEvent) => {
      position.entry = undefined
      if (!(event.target instanceof Element) || event.target.closest('button')) return
      const card = event.target.closest<HTMLElement>('[data-pin-id]')
      if (!card?.dataset.pinId) return
      const link = event.target.closest<HTMLAnchorElement>('a[href]')
      if (!isCurrentTabClick(event, link?.target, false, link?.getAttribute('download'))) return
      position.entry = {
        card: card.dataset.pinId,
        offset: cardOffset(main, card),
        keyboardLink: event.detail === 0 ? link?.getAttribute('href') ?? undefined : undefined,
      }
    }
    const save = () => {
      position.top = main.scrollTop
      position.left = main.scrollLeft
      positions.delete(location.key)
      positions.set(location.key, position)
      while (positions.size > 100) positions.delete(positions.keys().next().value!)
    }
    save()
    main.addEventListener('scroll', save, { passive: true })
    main.addEventListener('click', rememberEntry, true)
    return () => {
      stopRestoring?.()
      main.removeEventListener('scroll', save)
      main.removeEventListener('click', rememberEntry, true)
    }
  }, [location.key, location.pathname, navigation])

  return <main ref={ref} data-route-transition={transitioning || undefined}
    className={`app-workspace ${location.state?.workspaceSwitch && navigation === 'PUSH' ? 'panel-fade-in' : ''} h-full min-w-0 flex-1 overflow-y-auto [scrollbar-gutter:stable] ${fullBleed ? '' : sidePadding}`}>
    <div className={`mx-auto h-full w-full max-w-[2176px] ${fullBleed ? '' : `pb-16 ${topPadding}`}`}>
      {children}
    </div>
  </main>
}
