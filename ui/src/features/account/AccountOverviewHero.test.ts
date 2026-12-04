import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { AccountFunds, SymbolControlValue } from '@/features/account/AccountOverviewHero'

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

test('品种摘要对禁投和风险着色', () => {
  const value = (text: string | null) => renderToStaticMarkup(createElement(SymbolControlValue, { text }))
  expect(value('禁投 1')).toBe('<span class="text-warn">禁投 1</span>')
  expect(value('禁投 1、风险 2')).toBe('<span class="text-warn">禁投 1、风险 2</span>')
  expect(value('风险 2')).toBe('<span class="text-warn">风险 2</span>')
  expect(value(null)).toBe('—')
  expect(value('未设限')).toBe('未设限')
})
