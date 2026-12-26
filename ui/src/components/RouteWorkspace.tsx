import { useContext, useLayoutEffect, useRef, type ReactNode } from 'react'
import { matchPath, UNSAFE_ViewTransitionContext, useLocation, useNavigationType } from 'react-router'
import { cardPosition, restoreCardPosition, type CardPosition } from '@/components/cardPosition'

interface Position { top: number; left: number; card?: CardPosition }
const positions = new Map<string, Position>()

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
  const transition = useContext(UNSAFE_ViewTransitionContext)
  const settingsTransition = transition.isTransitioning
    && transition.currentLocation.pathname === transition.nextLocation.pathname
    && ['settings', 'accountSettings'].some(key =>
      new URLSearchParams(transition.currentLocation.search).get(key) !== new URLSearchParams(transition.nextLocation.search).get(key))
  const previousPath = useRef(location.pathname)
  useLayoutEffect(() => {
    const main = ref.current
    if (!main) return
    const changedPage = previousPath.current !== location.pathname
    previousPath.current = location.pathname
    const previous = navigation === 'POP' ? positions.get(location.key) : undefined
    if (previous || changedPage) main.scrollTo({ ...(previous ?? { top: 0, left: 0 }), behavior: 'instant' })
    const save = (card?: CardPosition) => {
      positions.delete(location.key)
      positions.set(location.key, { top: main.scrollTop, left: main.scrollLeft, card })
      while (positions.size > 100) positions.delete(positions.keys().next().value!)
    }
    const scroll = () => save()
    const remember = (event: MouseEvent) => save(cardPosition(main, event))
    const stop = previous?.card && restoreCardPosition(main, previous.card)
    save()
    main.addEventListener('scroll', scroll, { passive: true })
    main.addEventListener('click', remember, true)
    return () => {
      stop?.()
      main.removeEventListener('scroll', scroll)
      main.removeEventListener('click', remember, true)
    }
  }, [location.key, location.pathname, navigation])

  return <main ref={ref} data-settings-transition={settingsTransition || undefined}
    className={`app-workspace h-full min-w-0 flex-1 overflow-y-auto [scrollbar-gutter:stable] ${fullBleed ? '' : sidePadding}`}>
    <div className={`mx-auto h-full w-full max-w-[2176px] ${fullBleed ? '' : `pb-16 ${topPadding}`}`}>
      {children}
    </div>
  </main>
}
