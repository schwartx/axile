import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { create } from 'zustand'
import { subscribeEstimate, valuationNotice, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { cardPerformance, currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import { useLiveConnection } from '@/stores/liveConnection'
import type { AccountDashboardItem, ChannelCapability } from '@/types/api'

const usePreferences = create<Record<number, boolean>>(() => ({}))

function initialPreference(accountId: number) {
  try { return localStorage.getItem(`axile:equity-estimate:${accountId}`) !== 'false' } catch { return true }
}

export function useEquityEstimate(accountId: number, channel: ChannelCapability | null | undefined, ready: boolean, busy: boolean) {
  const supported = !!channel?.realtime_equity
  const help = channel?.equity_help
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (supported && initialPreference(accountId)))
  const connected = useLiveConnection(state => state.connected)
  const [frame, setFrame] = useState<{ accountId: number; estimate: Estimate | null; status: NonNullable<Sample>['status'] | null } | null>(null)
  const display = supported && enabled && !busy && (ready || !connected)
  useEffect(() => {
    if (!display) {
      setFrame(null)
      return
    }
    // 重连期间只保留同一账户的展示值，不沿用连接状态。
    const markStale = () => setFrame(last => last?.estimate ? { ...last, status: null } : null)
    if (!ready) {
      markStale()
      return
    }
    let timer: number
    const unsubscribe = subscribeEstimate(accountId, next => {
      window.clearTimeout(timer)
      setFrame(last => ({
        accountId,
        estimate: next?.status === 'ok' ? next : last?.accountId === accountId ? last.estimate : null,
        status: next?.status ?? null,
      }))
      timer = window.setTimeout(markStale, 3500)
    })
    return () => { window.clearTimeout(timer); unsubscribe() }
  }, [display, ready, accountId])

  const current = display && frame?.accountId === accountId ? frame : null
  const estimate = current?.estimate?.price_basis === 'mark' && current.status !== 'ok' ? null : current?.estimate ?? null
  const stale = estimate && (!ready || current?.status !== 'ok')
  const waiting = display && ready && (!current?.status || current.status === 'quotes')
  const reason = current?.status === 'refresh' ? '持仓待核对' : stale ? '上次估值 · 待更新' : !ready ? '未连接'
    : busy ? '操作中暂停' : estimate ? valuationNotice(estimate) : current?.status === 'quotes' ? '等待行情' : '等待估值'
  const notice = supported && enabled ? reason : null
  const toggle = supported && <>
    <span className="inline-flex items-center gap-1">
      <AccessibilitySwitch compact checked={enabled} labelledBy={id} describedBy={id + '-help'} onChange={value => {
        usePreferences.setState({ [accountId]: value })
        try { localStorage.setItem(`axile:equity-estimate:${accountId}`, String(value)) } catch { /* 仍可在当前页面切换。 */ }
      }} />
      <span id={id}>实时估值</span>
      <span id={id + '-help'} className="sr-only">{help}</span>
      <Tooltip content={help} placement="down">
        <button type="button" aria-label="实时估值说明" onClick={event => event.currentTarget.focus()}
          className="inline-flex size-6 cursor-help items-center justify-center rounded text-ink-3 hover:text-ink-2 focus-visible:outline-2 focus-visible:outline-accent">
          <CircleHelp size={14} aria-hidden />
        </button>
      </Tooltip>
    </span>
    {notice && <span className={waiting ? 'opacity-85 motion-safe:animate-pulse' : undefined}>{reason}</span>}
  </>
  return { estimate, toggle, notice, estimateEnabled: supported && enabled }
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
  if (estimate.equity == null) return { equity: null, pct: null, dayLabel: '较查询时' }
  const close = item.previous_close
  const daily = estimate.price_basis !== 'mark' && close != null && close > 0 && item.live_daily_return != null && item.asset_observed_at
    && shanghaiDay(item.asset_observed_at) === shanghaiDay(estimate.observed_at)
    && shanghaiDay(estimate.observed_at) === shanghaiDay(new Date().toISOString())
    && Math.abs(item.total_asset / close - 1 - item.live_daily_return) < 1e-9
  const base = daily ? close : estimate.base
  return { equity: estimate.equity, pct: base > 0 ? (estimate.equity / base - 1) * 100 : null, dayLabel: daily ? '今日' : '较查询时' }
}
