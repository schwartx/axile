import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { useAccountNavigation } from '@/features/account/useAccountNavigation'
import { AccountNavigation } from '@/features/account/AccountNavigation'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { useDomainStore } from '@/stores/domain'
import type { AccountDashboardItem } from '@/types/api'

test('顶部导航匹配账户渠道，执行详情保留自己的返回路径', () => {
  const state = useDomainStore.getInitialState()
  const previous = state.accounts
  state.accounts = [
    { account_id: 1, name: '期货账户', trade_channel: 'tq', market: '期货' },
    { account_id: 2, name: '信号账户', trade_channel: SIGNAL_CHANNEL, market: '期货' },
  ] as AccountDashboardItem[]
  function Navigation() {
    const navigation = useAccountNavigation()
    return navigation ? createElement(AccountNavigation, { navigation }) : null
  }
  function render(path: string) {
    const router = createMemoryRouter([{ path: '*', element: createElement(Navigation) }], { initialEntries: [path] })
    try {
      return renderToStaticMarkup(createElement(RouterProvider, { router }))
    } finally {
      router.dispose()
    }
  }
  try {
    const overview = render('/accounts/1')
    expect(overview).toMatch(/<a [^>]*aria-current="page"[^>]*>.*?期货账户<\/span><span [^>]*>[^<]+ · 期货<\/span><\/a>/)
    const history = render('/accounts/1/history')
    expect(history).not.toContain('aria-haspopup="listbox"')
    expect(history).toMatch(/<a [^>]*href="\/accounts\/1"[^>]*>.*?期货账户<\/span><span [^>]*>[^<]+ · 期货<\/span><\/a>/)
    expect(history).toContain('关闭实盘绩效标签')
    expect(history).toContain('href="/accounts/1/executions"')
    expect(history).toMatch(/<a (?=[^>]*href="\/accounts\/1\/history")(?=[^>]*aria-current="page")[^>]*>实盘绩效<\/a>/)
    const editor = render('/accounts/1/edit/notification')
    expect(editor).toContain('href="/accounts/1"')
    expect(editor).toMatch(/<a [^>]*aria-current="page"[^>]*>通知函数<\/a>/)
    expect(editor).not.toContain('执行记录')
    expect(render('/accounts/2/signals')).toContain('关闭信号记录标签')
    expect(render('/accounts/2/history')).toBe('')
    expect(render('/accounts/1/executions/42')).toBe('')
  } finally {
    state.accounts = previous
  }
})
