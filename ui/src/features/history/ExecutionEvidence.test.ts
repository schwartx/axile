import { describe, expect, it } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { buildExecutionDetail } from '@/features/account/executionDetail'
import { ExecutionActionsTable, ExecutionEvidence } from '@/features/history/ExecutionEvidence'

function renderEvidence(includeUnreached = false, noop = false, detail = false) {
  const symbols = [
    { symbol: 'ag2612', status: noop ? 'NOOP' : 'SUCCEEDED', before: 0, target: noop ? 0 : 2, after: noop ? 0 : 2, filled: noop ? 0 : 2, avg_price: noop ? null : 1782.73, reached: true },
    ...(includeUnreached ? [{ symbol: 'rb2610', status: 'PARTIAL', before: 0, target: -3, after: -1, filled: -1, avg_price: 3000, reached: false, error: '目标未完成: 当前持仓=-1.0，目标持仓=-3.0' }] : []),
  ]
  const summary = {
      status: noop ? 'NOOP' : 'PARTIAL', error: noop ? null : '最终账户查询失败',
      symbol_results: Object.fromEntries(symbols.map(s => [s.symbol, { status: s.status, final_volume: s.after }])),
      reconciliation: { account: { source_before: 'real', source_after: null }, symbols },
  }
  const model = buildExecutionDetail([], [], null, summary)
  if (detail) return renderToStaticMarkup(createElement(ExecutionActionsTable, { model, currency: 'CNY', hideNoop: true }))
  return renderToStaticMarkup(createElement(ExecutionEvidence, { model, currency: 'CNY' }))
}

describe('ExecutionEvidence', () => {
  it('整体收尾失败仍展示已到位品种的动作和成交均价', () => {
    const html = renderEvidence()
    expect(html).toContain('ag2612')
    expect(html).toContain('text-position-increase">建仓')
    expect(html).toContain('1,782.73')
    expect(html).toContain('已到位')
    expect(html).not.toContain('本次无调仓动作')
  })

  it('部分到位同时保留已完成和未完成品种', () => {
    const html = renderEvidence(true)
    expect(html).toContain('ag2612')
    expect(html).toContain('rb2610')
    expect(html).toMatch(/rb2610<span[^>]*>净空<\/span>/)
    expect(html).toMatch(/ag2612<span[^>]*>净多<\/span>/)
    expect(html).toContain('建仓 3')
    expect(html).toContain('bg-down/15 text-down">净卖出 1</span>，现持 1，距目标 2')
    expect(html).toContain('已到位')
    expect(html).toContain('bg-warn-soft text-warn">未完成</span>')
  })

  it('未成交的加仓和已到位的空头减仓分别呈现计划与实际', () => {
    const symbols = [
      { symbol: 'c2701', status: 'FAILED', before: 2, target: 3, after: 2, filled: 0, reached: false, tca: { arrival_mid: 2172.5 } },
      { symbol: 'm2701', status: 'SUCCEEDED', before: -2, target: -1, after: -1, filled: 1, reached: true },
    ]
    const model = buildExecutionDetail([], [], null, { status: 'PARTIAL', reconciliation: { account: { source_before: 'real', source_after: 'real' }, symbols } })
    const html = renderToStaticMarkup(createElement(ExecutionEvidence, { model, currency: 'CNY' }))
    expect(html).toContain('加仓 1')
    expect(html).toContain('未记录成交，仍持 2，距目标 1')
    expect(html).toContain('2,172.5 → —')
    expect(html).toContain('减仓 1')
    expect(html).toContain('bg-up/15 text-up">净买入 1</span>，现持 1')
  })

  it('持仓不变且没有成交仍展示无调仓动作', () => {
    const html = renderEvidence(false, true)
    expect(html).toContain('本次无调仓动作')
    expect(html).not.toContain('<table')
  })

  it('执行详情无需调仓时隐藏汇总，有未完成的调仓时保留表格', () => {
    expect(renderEvidence(false, true, true)).toBe('')
    expect(renderEvidence(true, true, true)).toContain('<table')
  })
})
