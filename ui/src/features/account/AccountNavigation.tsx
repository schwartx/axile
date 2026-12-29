import { useBeijingDay } from '@/lib/hooks/useBeijingDay'
import { executionDate } from '@/lib/scheduleTime'
import { useContext, useEffect, useLayoutEffect, useState, type MouseEvent } from 'react'
import { ChevronLeft, ChevronRight, CircleUserRound, X } from 'lucide-react'
import { useLocation, useViewTransitionState } from 'react-router'
import { Link, useNavigate } from '@/components/ui/nav'
import { useReturnToAccountSettings } from '@/features/account/useAccountSettingsLink'
import { Tooltip } from '@/components/ui/Tooltip'
import { Chip } from '@/components/ui/Card'
import { brokerLabel } from '@/features/dashboard/display'
import { useBrokerDescriptor } from '@/stores/brokers'
import { isCurrentTabClick } from '@/lib/navigationPreparation'
import { ExecutionTabs, type ExecutionTab, type useAccountNavigation } from '@/features/account/useAccountNavigation'
import { keepCurrentVisible } from '@/hooks/useScrollEdges'

type Navigation = NonNullable<ReturnType<typeof useAccountNavigation>>
type Page = Navigation['pages'][number] | ExecutionTab

// 重复点击当前页无需触发路由过渡，保留 Cmd/Ctrl 点击打开新标签页。
function keepCurrentPage(event: MouseEvent<HTMLAnchorElement>) {
  if (isCurrentTabClick(event)) event.preventDefault()
}

export function AccountNavigation({ navigation }: { navigation: Navigation }) {
  const { account, current, pages, editor } = navigation
  const today = useBeijingDay()
  const returnToSettings = useReturnToAccountSettings()
  // 直达账户时，交易接口目录可能晚于账户数据返回。
  useBrokerDescriptor(account.broker_type)
  const root = `/accounts/${account.account_id}`
  const nameTransition = useViewTransitionState(root)
  const navigate = useNavigate()
  const { search } = useLocation()
  const [executions, setExecutions] = useContext(ExecutionTabs)!
  // 顶栏按账户挂载，离开时一并丢弃正文登记的执行页。
  useLayoutEffect(() => () => setExecutions([]), [setExecutions])
  const [closed, setClosed] = useState<Page[]>([])
  const [queries, setQueries] = useState<Record<string, string>>({})

  // 侧栏和浏览器历史同样能打开已关闭的标签。只记住当前账户各页的筛选。
  useEffect(() => {
    if ('executionId' in current) return
    setClosed(items => items.includes(current) ? items.filter(item => item !== current) : items)
    const params = new URLSearchParams(search)
    if (current.value && !params.has('settings') && !params.has('accountSettings')) {
      setQueries(previous => previous[current.value] === search ? previous : { ...previous, [current.value]: search })
    }
  }, [current, search])

  const tabs: Page[] = pages.filter(page => page.value && (!closed.includes(page) || page === current))
  if (pages.some(page => page.value === 'executions')) tabs.push(...executions)
  const url = (page: Page) => `${root}/${page.value}${page.value === current.value ? search : queries[page.value] ?? ''}`
  const close = (page: Page) => {
    if ('back' in page) {
      setExecutions(items => items.filter(item => item.value !== page.value))
      if (page.value === current.value) navigate(page.back.to, { replace: true, state: page.back.state, viewTransition: page.back.viewTransition })
      return
    }
    setClosed(items => [...items, page])
    if (page === current) {
      const next = tabs.find(item => item !== page)
      navigate(next ? url(next) : root, { replace: true, viewTransition: false, state: next && 'state' in next ? next.state : undefined })
    }
  }

  return <nav aria-label="账户页面导航" className="order-last flex w-full min-w-0 max-w-full items-center gap-1 md:order-none md:flex-1">
    {editor && <Tooltip content="返回账户设置">
      <button type="button" aria-label="返回账户设置" onClick={() => returnToSettings(account.account_id, editor.section)}
        className="grid size-8 shrink-0 cursor-pointer place-items-center rounded-lg text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
        <ChevronLeft size={18} aria-hidden />
      </button>
    </Tooltip>}
    <Link workspaceSwitch to={root} title={account.name} aria-current={!current.value ? 'page' : undefined}
      onClick={!current.value ? keepCurrentPage : undefined}
      className="flex min-h-8 min-w-0 max-w-[min(20rem,45%)] shrink-0 items-center gap-1.5 max-[460px]:flex-col max-[460px]:items-start max-[460px]:justify-center max-[460px]:gap-0.5 rounded-lg px-2 text-sm font-semibold text-ink-2 hover:bg-fill hover:text-ink-1 aria-current:bg-fill aria-current:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
      <CircleUserRound size={16} aria-hidden className="hidden shrink-0 text-accent sm:block" />
      <span className="max-w-full truncate [view-transition-class:account-name]"
        style={nameTransition ? { viewTransitionName: `account-name-${account.account_id}` } : undefined}>{account.name}</span>
      <Chip style={nameTransition ? { viewTransitionName: `account-broker-${account.account_id}` } : undefined}
        className="[view-transition-class:account-broker] shrink-0 whitespace-nowrap font-normal max-[460px]:px-1 max-[460px]:py-0">
        {brokerLabel(account.broker_type, account.market)}
      </Chip>
    </Link>
    {(editor || tabs.length > 0) && <ChevronRight size={15} aria-hidden className="shrink-0 text-ink-3" />}
    {editor && <h1 aria-current="page" className="shrink-0 px-2 text-sm font-medium text-ink-1">{editor.label}</h1>}
    <div className="@container/tabs flex min-w-0 flex-1 items-center gap-1 overflow-x-auto whitespace-nowrap">
      {tabs.map(page => {
        const active = page.value === current.value
        const time = 'back' in page ? page.time : undefined
        const date = time && executionDate(time.slice(0, 10), today)
        const duplicate = time && executions.some(other => other !== page && other.label === page.label && other.time === time)
        const id = 'back' in page && (!time || duplicate) ? page.executionId.slice(0, 6) : ''
        const label = [page.label, date, time?.slice(11), id].filter(Boolean).join(' ')
        return <div key={page.value} ref={active ? keepCurrentVisible : undefined}
          className={`group/tab flex min-h-8 shrink-0 items-center rounded-lg pr-0.5 ${active ? 'bg-fill text-ink-1' : 'text-ink-2 hover:bg-bg-subtle'}`}>
          <Link workspaceSwitch to={url(page)} aria-current={active ? 'page' : undefined}
            aria-label={time ? label : undefined} state={'state' in page ? page.state : undefined}
            title={'back' in page ? [page.time, page.executionId].filter(Boolean).join(' · ') : undefined}
            onClick={active ? keepCurrentPage : undefined}
            className="peer flex min-h-8 items-center rounded-lg pr-1 pl-2 text-sm font-medium hover:text-ink-1 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent sm:pl-2.5">
            {time ? <span className="grid grid-cols-[auto_auto] gap-x-1 leading-tight @min-[18rem]/tabs:flex">
              {page.label}
              <span className="col-span-2 row-start-2 text-xs text-ink-2 @min-[18rem]/tabs:text-sm">{date}</span>
              <span>{time.slice(11)}{id && ` · ${id}`}</span>
            </span> : label}
          </Link>
          <button type="button" aria-label={`关闭${label}标签`} onClick={() => close(page)}
            className={`grid size-6 cursor-pointer place-items-center rounded-md text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent ${
              active ? '' : 'pointer-events-none opacity-0 group-hover/tab:pointer-events-auto group-hover/tab:opacity-100 peer-focus-visible:pointer-events-auto peer-focus-visible:opacity-100 focus-visible:pointer-events-auto focus-visible:opacity-100'
            }`}>
            <X size={13} aria-hidden />
          </button>
        </div>
      })}
    </div>
  </nav>
}
