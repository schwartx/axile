import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { AppSidebar } from './AppSidebar'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { useDomainStore } from '@/stores/domain'
import type { AccountDashboardItem } from '@/types/api'

test('桌面侧栏完全收起，保留移动导航，展开后可调整宽度', () => {
  const domain = useDomainStore.getInitialState()
  const previous = domain.accounts
  domain.accounts = [{ account_id: 7, name: '信号账户', trade_channel: SIGNAL_CHANNEL, market: 'A股' } as AccountDashboardItem]
  try {
    const render = (desktopCollapsed: boolean, path = '/accounts/7/signals') => renderToStaticMarkup(createElement(MemoryRouter, {
      initialEntries: [path],
    }, createElement(AppSidebar, { desktopCollapsed })))
    const collapsed = render(true)
    expect(collapsed).toContain('--sidebar-width:0px')
    expect(collapsed).toContain('md:invisible')
    expect(collapsed).not.toContain('popover="auto"')
    expect(collapsed.match(/aria-label="功能导航"/g)).toHaveLength(1)
    expect(collapsed).not.toContain('aria-label="调整侧栏宽度"')

    const expanded = render(false)
    expect(expanded).toContain('--sidebar-width:184px')
    expect(expanded).toContain('>系统告警</span>')
    expect(expanded).toContain('aria-label="调整侧栏宽度"')
    expect(expanded).not.toContain('popover="auto"')

    const notificationPath = '/accounts/7/edit/notification'
    expect(collapsed).toContain(`href="${notificationPath}"`)
    expect(render(false, notificationPath)).toMatch(/<a(?=[^>]*href="\/accounts\/7\/edit\/notification")(?=[^>]*aria-current="page")[^>]*>.*?>通知</)
  } finally {
    domain.accounts = previous
  }
})
