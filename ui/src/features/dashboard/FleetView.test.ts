import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { FleetView } from '@/features/dashboard/FleetView'
import type { AccountDashboardItem, ChannelCapability } from '@/types/api'

const channels = [
  {
    channel: 'ctp', market: 'ctp', portfolio: { market_label: '期货' }, units: { quantity_label: '手' },
    defaults: { long_leverage: 1, short_leverage: 1 }, ui: { show_short_leverage: true },
  } as ChannelCapability,
  {
    channel: 'binance', ui: { position_value_decimals: 3 }, defaults: {}, units: {}, portfolio: {},
  } as ChannelCapability,
  {
    channel: 'gm', market: 'ashare', portfolio: { market_label: 'A股' }, units: { quantity_label: '股' },
    defaults: { long_leverage: 1, short_leverage: 1 }, ui: { show_short_leverage: false },
  } as ChannelCapability,
  {
    channel: 'rebalance_signal', supports_trading: false,
    defaults: { long_leverage: 1.5, short_leverage: 1 }, ui: { show_short_leverage: true },
  } as ChannelCapability,
]

function render(
  positions: AccountDashboardItem['positions'],
  observedAt: string | null = '2026-12-02T13:50:00',
  account: Partial<AccountDashboardItem> = {},
) {
  const item: AccountDashboardItem = {
    account_id: 1,
    name: 'test',
    remark: null,
    market: '期货',
    trade_channel: 'rebalance_signal',
    is_started: false,
    portfolio_id: null,
    is_scheduled: false,
    next_run_time: null,
    total_asset: 100_000,
    currency: 'CNY',
    holdings_count: positions?.length ?? null,
    positions,
    position_weights: [],
    asset_observed_at: observedAt,
    last_is_success: null,
    last_exec_at: null,
    last_output_status: null,
    off_symbol_count: null,
    ...account,
  }
  const router = createMemoryRouter([
    { path: '/', element: createElement(FleetView, { items: [item], portfolioNames: new Map(), channels }) },
  ])
  try {
    return renderToStaticMarkup(createElement(RouterProvider, { router }))
  } finally {
    router.dispose()
  }
}

test('账户卡只为交易渠道显示连接开关和详情', () => {
  const signal = render([])
  const trading = render([], null, { trade_channel: 'ctp' })
  expect(signal).not.toContain('aria-label="账户连接"')
  expect(signal).not.toContain('aria-label="连接详情')
  expect(trading).toContain('aria-label="账户连接"')
  expect(trading).toContain('aria-label="连接详情')
})

test('账户卡显示实际多空持仓及市值，无估值时仍显示数量', () => {
  const html = render([
    { symbol: 'c2701', direction: '多头', volume: 3, market_value: 12_500 },
    { symbol: 'c2701', direction: '空头', volume: 1 },
  ])
  const list = html.match(/<ul[^>]+aria-label="当前持仓"[^>]*>(.*?)<\/ul>/)?.[1] ?? ''
  expect(list.match(/<li /g)).toHaveLength(2)
  expect(list.replace(/<[^>]+>/g, ' ')).toMatch(/c2701\s+多 3 手\s+￥12,500\s+c2701\s+空 1 手\s+—/)
})

test('渠道指定三位小数时持仓市值补足三位', () => {
  const html = render([{ symbol: 'BTC', direction: '多头', volume: 1, market_value: 12.34 }], null, { trade_channel: 'binance' })
  expect(html).toContain('￥12.340')
})

test('账户卡区分空仓、未知和未查询的持仓', () => {
  expect(render([])).toContain('>空仓<')
  expect(render(null)).toContain('>持仓待刷新<')
  expect(render(null, null)).toContain('>持仓尚未查询<')
})

test('暂停且未绑定组合的账户仍显示配置杠杆，保留零值并读取渠道默认值', () => {
  const html = render([], null, { trade_channel: 'ctp', long_leverage: 0, short_leverage: null })
  expect(html).toContain('>未绑定组合<')
  expect(html).toContain('>多 0× / 空 1×<')
})

test('调仓信号按组合市场决定是否展示空头，默认倍数来自信号渠道', () => {
  expect(render([], null)).toContain('>多 1.5× / 空 1×<')
  const html = render([], null, { market: 'A股' })
  expect(html).toContain('>1.5×<')
  expect(html).not.toContain('空 1×')
})

test('当前账户卡提供带置顶状态的独立按钮', () => {
  expect(render([])).toMatch(/<button[^>]*aria-label="置顶账户 test"[^>]*aria-pressed="false"/)
})
