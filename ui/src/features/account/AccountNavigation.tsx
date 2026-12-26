import { useEffect, useState, type MouseEvent } from 'react'
import { ChevronLeft, ChevronRight, CircleUserRound, X } from 'lucide-react'
import { useLocation, useViewTransitionState } from 'react-router'
import { Link, useNavigate } from '@/components/ui/nav'
import { useReturnToAccountSettings } from '@/features/account/useAccountSettingsLink'
import { Tooltip } from '@/components/ui/Tooltip'
import { Chip } from '@/components/ui/Card'
import { brokerLabel } from '@/features/dashboard/display'
import { useBrokerDescriptor } from '@/stores/brokers'
import { isCurrentTabClick } from '@/lib/navigationPreparation'
import type { useAccountNavigation } from '@/features/account/useAccountNavigation'

type Navigation = NonNullable<ReturnType<typeof useAccountNavigation>>
type Page = Navigation['current']

// 重复点击当前页无需触发路由过渡，保留 Cmd/Ctrl 点击打开新标签页。
function keepCurrentPage(event: MouseEvent<HTMLAnchorElement>) {
  if (isCurrentTabClick(event)) event.preventDefault()
}

export function AccountNavigation({ navigation }: { navigation: Navigation }) {
  const { account, current, pages, editor } = navigation
  const returnToSettings = useReturnToAccountSettings()
  // 直达账户时，交易接口目录可能晚于账户数据返回。
  useBrokerDescriptor(account.broker_type)
  const root = `/accounts/${account.account_id}`
  const nameTransition = useViewTransitionState(root)
  const navigate = useNavigate()
  const { search } = useLocation()
  const [closed, setClosed] = useState<Page[]>([])
  const [queries, setQueries] = useState<Record<string, string>>({})

  // 侧栏和浏览器历史同样能打开已关闭的标签。只记住当前账户各页的筛选。
  useEffect(() => {
    setClosed(items => items.includes(current) ? items.filter(item => item !== current) : items)
    const params = new URLSearchParams(search)
    if (current.value && !params.has('settings') && !params.has('accountSettings')) {
      setQueries(previous => previous[current.value] === search ? previous : { ...previous, [current.value]: search })
    }
  }, [current, search])

  const tabs = pages.filter(page => page.value && (!closed.includes(page) || page === current))
  const url = (page: Page) => `${root}/${page.value}${page === current ? search : queries[page.value] ?? ''}`
  const close = (page: Page) => {
    setClosed(items => [...items, page])
    if (page === current) {
      const next = tabs.find(item => item !== page)
      navigate(next ? url(next) : root, { replace: true })
    }
  }

  return <nav aria-label="账户页面导航" className="order-last flex w-full min-w-0 max-w-full flex-wrap items-center gap-1 md:order-none md:mr-auto md:w-auto">
    {editor && <Tooltip content="返回账户设置">
      <button type="button" aria-label="返回账户设置" onClick={() => returnToSettings(account.account_id, editor.section)}
        className="grid size-8 shrink-0 cursor-pointer place-items-center rounded-lg text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
        <ChevronLeft size={18} aria-hidden />
      </button>
    </Tooltip>}
    <Link to={root} title={account.name} aria-current={!current.value ? 'page' : undefined}
      onClick={!current.value ? keepCurrentPage : undefined}
      className="flex min-h-8 min-w-[min(100%,11rem)] max-w-80 items-center gap-1.5 rounded-lg px-2 text-sm font-semibold text-ink-2 hover:bg-fill hover:text-ink-1 aria-current:bg-fill aria-current:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
      <CircleUserRound size={16} aria-hidden className="hidden shrink-0 text-accent sm:block" />
      <span className="max-w-full truncate [view-transition-class:account-name]"
        style={nameTransition ? { viewTransitionName: `account-name-${account.account_id}` } : undefined}>{account.name}</span>
      <Chip style={nameTransition ? { viewTransitionName: `account-broker-${account.account_id}` } : undefined}
        className="[view-transition-class:account-broker] max-w-[60%] shrink-0 truncate font-normal max-[460px]:px-1 max-[460px]:py-0">
        {brokerLabel(account.broker_type, account.market)}
      </Chip>
    </Link>
    {(editor || tabs.length > 0) && <ChevronRight size={15} aria-hidden className={editor ? 'shrink-0 text-ink-3' : 'shrink-0 text-ink-3 max-[540px]:hidden'} />}
    {editor && <h1 aria-current="page" className="shrink-0 px-2 text-sm font-medium text-ink-1">{editor.label}</h1>}
    {tabs.length > 0 && <div className="flex max-w-full flex-wrap items-center gap-1 max-[540px]:basis-full">
      {tabs.map(page => <div key={page.value}
        className={`group/tab flex h-8 shrink-0 items-center rounded-lg pr-0.5 ${page === current ? 'bg-fill text-ink-1' : 'text-ink-2 hover:bg-bg-subtle'}`}>
        <Link to={url(page)} aria-current={page === current ? 'page' : undefined}
          onClick={page === current ? keepCurrentPage : undefined}
          className="flex h-full items-center rounded-lg pr-1 pl-2 text-sm font-medium hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent sm:pl-2.5">
          {page.label}
        </Link>
        <button type="button" aria-label={`关闭${page.label}标签`} onClick={() => close(page)}
          className={`grid size-6 cursor-pointer place-items-center rounded-md text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent ${
            page === current ? '' : 'pointer-events-none opacity-0 group-hover/tab:pointer-events-auto group-hover/tab:opacity-100 group-has-focus-visible/tab:pointer-events-auto group-has-focus-visible/tab:opacity-100'
          }`}>
          <X size={13} aria-hidden />
        </button>
      </div>)}
    </div>}
  </nav>
}
