import { expect, test } from 'bun:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { PerformanceChart } from '@/components/viz/PerformanceChart'
import { ContributionChart } from '@/features/history/ContributionChart'
import type { AnalysisChart, AnalysisExecutionSummary } from '@/lib/api/performance'

test('首屏图表仅凭轻量曲线和执行摘要显示读数与键盘操作', () => {
  const data: AnalysisChart['result'] = {
    range: 'all', engine_version: 'test', backtest_included: false,
    settings: { backtest_weight_type: 'cs', backtest_fee_rate: 0 }, baseline: null, end: null,
    observation_count: 2, record_count: 2, used_record_count: 2, invalid_asset_count: 0, skips: null,
    bindings: [{ time: '2025-12-31T23:59:36Z', portfolio_id: 4 }], calendar: { status: 'not_required', calendar_id: null, label: null, closed_ranges: [], unavailable_ranges: [] },
    points: [1, 2].map(record_id => ({
      record_id, date: `2026-01-0${record_id}`, observed_at: `2026-01-0${record_id}T00:00:00Z`,
      account_return: record_id / 100, portfolio_return: null,
      account_daily_return: null, portfolio_daily_return: null, difference: null,
    })),
  }
  Object.defineProperty(data, 'executions', { get: () => { throw new Error('完整执行记录不属于图表输入') } })
  const execution: AnalysisExecutionSummary = {
    record_id: 2, execution_id: 'execution-2', time_ms: Date.parse('2026-01-02T00:00:00Z'),
    created_at: null, is_success: 1, noop: false, has_transactions: true, trade_symbols: ['rb'],
    duration_sec: null, symbol_count: null, position_count: null, positions_present: false, reason: null,
    summary: { value: 123.4, cost: null, lossBp: null, coverage: null, count: 1, covered: 0, amountComplete: true, fees: {}, feeCovered: 0 },
  }
  const html = renderToStaticMarkup(createElement(PerformanceChart, {
    accountId: 7, data, executionIndex: [execution], daily: false, backtestMode: 'sized', scaleMode: 'natural',
    costs: new Map(), intervalCost: null, selection: null, onSelect: () => {}, portfolioNames: new Map([[4, '组合甲']]), showExecutions: true,
  }))
  expect(html).not.toMatch(/(?:本次|末次)执行/)
  expect(html.indexOf('data-testid="performance-returns"')).toBeLessThan(html.indexOf('data-testid="performance-chart"'))
  expect(html.indexOf('data-testid="chart-readout"')).toBeGreaterThan(html.indexOf('data-testid="performance-chart"'))
  expect(html).toContain('aria-label="组合绑定 · 组合甲" aria-disabled="false"')
  expect(html).toContain('成交额')
  expect(html).toContain('<span class="opacity-0">123.4</span>')
  expect(html).toContain('数据不完整')
  expect(html).toContain('tabindex="0"')
  expect(html).toContain('data-chart="time-series"')
  expect(html).toContain('data-testid="return-axis"')
  expect(html).toContain('Enter / 空格选择')
  expect(html).not.toContain('持仓状态未知')
})

test('单品种曲线层与网格画布分离，仅主图参与品种切换', () => {
  const props = {
    rows: [], currency: 'USDT', scaleMode: 'natural' as const,
    points: ['2026-01-01', '2026-01-02'].map(date => ({
      date, account_return: null, portfolio_return: null,
      account_daily_return: null, portfolio_daily_return: null, difference: null,
    })),
  }
  const main = renderToStaticMarkup(createElement(ContributionChart, {
    ...props, executions: { rows: [], symbol: 'BTCUSDT', accountId: 7, snapshotId: 's1', range: 'all', visible: true },
  }))
  expect(main).toMatch(/<canvas aria-hidden="true"[^>]*><\/canvas><canvas aria-hidden="true"[^>]*data-chart-series="contribution-series"/)
  expect(main).toMatch(/data-chart-series="contribution-series"[^>]*><\/canvas>.*<canvas[^>]*data-chart-overlay=""/)
  expect(main).toContain('data-testid="contribution-axis"')
  const panel = renderToStaticMarkup(createElement(ContributionChart, props))
  expect(panel).not.toContain('data-chart-series')
})
