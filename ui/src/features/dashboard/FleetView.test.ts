import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { FleetView } from '@/features/dashboard/FleetView'
import type { AccountDashboardItem, ChannelCapability } from '@/types/api'

const channels = [
  { channel: 'ctp', portfolio: { market_label: '期货' }, units: { quantity_label: '手' } } as ChannelCapability,
]

function render(positions: AccountDashboardItem['positions'], observedAt: string | null = '2026-12-02T13:50:00') {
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

test('账户卡显示实际多空持仓及市值，无估值时仍显示数量', () => {
  const html = render([
    { symbol: 'c2701', direction: '多头', volume: 3, market_value: 12_500 },
    { symbol: 'c2701', direction: '空头', volume: 1 },
  ])
  const list = html.match(/<ul[^>]+aria-label="当前持仓"[^>]*>(.*?)<\/ul>/)?.[1] ?? ''
  expect(list.match(/<li /g)).toHaveLength(2)
  expect(list.replace(/<[^>]+>/g, ' ')).toMatch(/c2701\s+多 3 手\s+￥12,500\.00\s+c2701\s+空 1 手\s+—/)
})

test('账户卡区分空仓、未知和未查询的持仓', () => {
  expect(render([])).toContain('>空仓<')
  expect(render(null)).toContain('>持仓待刷新<')
  expect(render(null, null)).toContain('>持仓尚未查询<')
})
