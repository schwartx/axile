import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { create } from 'zustand'
import { subscribeEstimate, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { cardPerformance, currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import type { AccountDashboardItem } from '@/types/api'

const usePreferences = create<Record<number, boolean>>(() => ({}))

function initialPreference(accountId: number) {
  try { return localStorage.getItem(`axile:equity-estimate:${accountId}`) !== 'false' } catch { return true }
}

const help = '每秒根据已订阅行情估算权益，不额外查询柜台。当日持仓盈亏按昨仓昨结价和今仓开仓价计算，仅计未平仓部分，不扣手续费。收益贡献为上次查询以来的盈亏变化除以查询时权益。可用资金和资金使用率沿用上次查询值。执行时暂停，估值不参与交易。'

export function useEquityEstimate(accountId: number, ctp: boolean, ready: boolean, busy: boolean) {
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (ctp && initialPreference(accountId)))
  const [sample, setSample] = useState<Sample>(null)
  const active = ctp && enabled && ready && !busy
  useEffect(() => {
    if (!active) return
    let timer: number
    const clear = () => setSample(null)
    const unsubscribe = subscribeEstimate(accountId, next => {
      window.clearTimeout(timer)
      setSample(next)
      timer = window.setTimeout(clear, 3500)
    })
    return () => { window.clearTimeout(timer); unsubscribe(); clear() }
  }, [active, accountId])

  const estimate = active && sample?.status === 'ok' ? sample : null
  const waiting = active && (!sample || sample.status === 'quotes')
  const reason = !ready ? '未连接' : busy ? '操作中暂停' : sample?.status === 'refresh' ? '请刷新资产'
    : sample?.status === 'quotes' ? '等待行情' : '等待估值'
  const toggle = ctp && <>
    <span className="inline-flex items-center gap-1">
      <AccessibilitySwitch compact checked={enabled} labelledBy={id} describedBy={id + '-help'} onChange={value => {
        usePreferences.setState({ [accountId]: value })
        try { localStorage.setItem(`axile:equity-estimate:${accountId}`, String(value)) } catch { /* 仍可在当前页面切换。 */ }
      }} />
      <span id={id}>实时估值</span>
      <span id={id + '-help'} className="sr-only">{help}</span>
      <Tooltip content={help}>
        <button type="button" aria-label="实时估值说明" onClick={event => event.currentTarget.focus()}
          className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 hover:text-ink-2 focus-visible:outline-2 focus-visible:outline-accent">
          <CircleHelp size={14} aria-hidden />
        </button>
      </Tooltip>
    </span>
    {enabled && !estimate && <span className={waiting ? 'opacity-85 motion-safe:animate-pulse' : undefined}>{reason}</span>}
  </>
  return { estimate, toggle, estimateEnabled: ctp && enabled }
}

// 仅在前收与已扣除出入金的日收益一致时使用前收，否则明确显示基准以来涨跌。
export function displayedEquity(item: AccountDashboardItem, estimate: Estimate | null) {
  if (!estimate) {
    const equity = currentEquity(item)
    const { pct, dayLabel } = cardPerformance(item.performance, Date.now(), {
      equity, observedAt: item.asset_observed_at, previousClose: item.previous_close, adjustedReturn: item.live_daily_return,
    })
    return { equity, pct, dayLabel }
  }
  const close = item.previous_close
  const daily = close != null && close > 0 && item.live_daily_return != null && item.asset_observed_at
    && shanghaiDay(item.asset_observed_at) === shanghaiDay(estimate.observed_at)
    && shanghaiDay(estimate.observed_at) === shanghaiDay(new Date().toISOString())
    && Math.abs(item.total_asset / close - 1 - item.live_daily_return) < 1e-9
  const base = daily ? close : estimate.base
  return { equity: estimate.equity, pct: base > 0 ? (estimate.equity / base - 1) * 100 : null, dayLabel: daily ? '今日' : '较查询时' }
}
