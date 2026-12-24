import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { create } from 'zustand'
import { subscribeEstimate, valuationNotice, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { currentEquity } from '@/features/dashboard/performance'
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
  const paused = busy && channel?.channel !== 'ctp'
  const display = supported && enabled && !paused && (ready || !connected)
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
  const estimate = current?.estimate?.price_basis && current.status !== 'ok' ? null : current?.estimate ?? null
  const stale = estimate && (!ready || current?.status !== 'ok')
  const waiting = display && ready && (!current?.status || current.status === 'quotes')
  const reason = current?.status === 'refresh' ? '持仓待核对' : stale ? '上次估值 · 待更新' : !ready ? '未连接'
    : paused ? '操作中暂停' : estimate ? valuationNotice(estimate) : current?.status === 'quotes' ? '等待行情' : '等待估值'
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

export function displayedEquity(item: AccountDashboardItem, estimate: Estimate | null) {
  const equity = estimate ? estimate.equity : currentEquity(item)
  if (item.trade_channel === 'ctp' || item.trade_channel === 'tq') {
    // 估值可能先于落库快照切换交易日。日期、本金和权益必须来自同一次资金观测。
    const tradingDay = (estimate ? estimate.trading_day : item.trading_day) || null
    const capital = estimate ? estimate.static_balance : item.live_daily_pnl?.capital
    if (!tradingDay || estimate?.expired || equity == null || capital == null || capital <= 0) {
      return { equity, pnl: null, tradingDay }
    }
    const amount = equity - capital
    const pct = amount / capital * 100
    return { equity, pnl: Number.isFinite(pct) ? { amount, pct } : null, tradingDay }
  }
  const daily = item.live_daily_pnl
  const today = shanghaiDay(new Date().toISOString())
  if (equity == null || !daily || !item.asset_observed_at || shanghaiDay(item.asset_observed_at) !== today
    || (estimate && shanghaiDay(estimate.observed_at) !== today)) {
    return { equity, pnl: null }
  }
  // 观测时的盈亏已扣除净入金，实时估值只补上此后的权益变动。
  const amount = daily.amount + (equity - item.total_asset)
  return { equity, pnl: { amount, pct: amount / daily.capital * 100 } }
}
