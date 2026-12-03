import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { AccountFunds } from '@/features/account/AccountOverviewHero'

function render(equity: number | null, availableCash: number | null) {
  return renderToStaticMarkup(createElement(AccountFunds, {
    equity, availableCash, currency: 'CNY',
  })).replace(/<[^>]+>/g, ' ').replace(/\s+/g, ' ')
}

test('资金摘要区分有效读数、零值和缺失快照', () => {
  expect(render(110013.86, 88011.09)).toContain('可用资金 88,011.09 ￥ 资金使用率 20.0%')
  expect(render(100, 0)).toContain('可用资金 0.00 ￥ 资金使用率 100.0%')
  expect(render(0, 0)).toContain('可用资金 0.00 ￥ 资金使用率 —')
  expect(render(null, null)).toContain('可用资金 — 资金使用率 —')
})
