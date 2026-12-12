import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { AppSidebar } from './AppSidebar'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { useDomainStore } from '@/stores/domain'
import type { AccountDashboardItem } from '@/types/api'

test('桌面侧栏收起后通过图标和浮层保留导航，展开后显示分割线', () => {
  const domain = useDomainStore.getInitialState()
  const previous = domain.accounts
  domain.accounts = [{ account_id: 7, name: '信号账户', trade_channel: SIGNAL_CHANNEL, market: 'A股' } as AccountDashboardItem]
  try {
    const render = (desktopCollapsed: boolean, path = '/accounts/7/signals', portfolioAccountId?: number) => renderToStaticMarkup(createElement(MemoryRouter, {
      initialEntries: [{ pathname: path, state: { portfolioAccountId } }],
    }, createElement(AppSidebar, { desktopCollapsed })))
    const collapsed = render(true)
    expect(collapsed).toContain('--sidebar-width:56px')
    expect(collapsed).toContain('aria-label="所有账户"')
    expect(collapsed).toContain('aria-label="高级设置"')
    expect(collapsed).not.toContain('aria-label="系统告警"')
    expect(collapsed).toMatch(/class="mt-auto flex flex-col items-center gap-2 pt-2".*?aria-label="当前账户 · 信号账户".*?aria-label="新建账户"/)
    expect(collapsed).toMatch(/popovertarget="sidebar-account-navigation"/i)
    expect(collapsed).toMatch(/id="sidebar-account-navigation"[^>]*popover="auto"[^>]*>.*?href="\/accounts\/7\/signals"/)
    expect(collapsed).not.toContain('aria-label="调整侧栏宽度"')

    const expanded = render(false)
    expect(expanded).toContain('--sidebar-width:184px')
    expect(expanded).toContain('>系统告警</span>')
    expect(expanded).toContain('aria-label="调整侧栏宽度"')
    expect(expanded).not.toContain('popover="auto"')

    const editor = '/portfolios/3/edit'
    expect(render(true, editor)).toMatch(/aria-label="所有组合" aria-current="page"/)
    expect(render(true, editor, 7)).toMatch(/aria-label="当前账户 · 信号账户" aria-current="location"/)
    expect(render(false, editor, 7)).toMatch(/<a (?=[^>]*aria-current="page")(?=[^>]*href="\/accounts\/7")[^>]*>/)

    const notificationPath = '/accounts/7/edit/notification'
    expect(collapsed).toContain(`href="${notificationPath}"`)
    expect(render(false, notificationPath)).toMatch(/<a(?=[^>]*href="\/accounts\/7\/edit\/notification")(?=[^>]*aria-current="page")[^>]*>.*?>通知</)
    domain.accounts = [{ ...domain.accounts[0]!, trade_channel: 'tq' } as AccountDashboardItem]
    expect(render(false, notificationPath)).toMatch(/<a [^>]*aria-current="page"[^>]*>.*?>账户设置<\/span>/)
  } finally {
    domain.accounts = previous
  }
})
