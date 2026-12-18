import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { create } from 'zustand'
import { subscribeEstimate, valuationNotice, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import type { Connection } from '@/lib/api/runtime/account_pb'
import { watchAccount } from '@/lib/api/runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import type { AccountDashboardItem, ChannelCapability } from '@/types/api'

const usePreferences = create<Record<number, boolean>>(() => ({}))

function initialPreference(accountId: number) {
  try { return localStorage.getItem(`axile:equity-estimate:${accountId}`) !== 'false' } catch { return true }
}

function watchDetail(accountId: number, includeEquity: boolean, onConnection: (value: Connection | null) => void, receive: (sample: Sample, ttl: number) => void, reset: () => void) {
  const controller = new AbortController()
  const { signal } = controller
  const decoder = new TextDecoder()
  let retry: number | undefined
  let expiry: number | undefined
  let delay = 1000

  async function connect() {
    let instance: string | undefined
    let revision = -1n
    try {
      for await (const update of watchAccount(accountId, { equity: includeEquity }, signal)) {
        if (signal.aborted) return
        if (update.reset || instance !== update.instanceId) {
          instance = update.instanceId
          onConnection(null)
          reset()
        } else if (update.revision <= revision) continue
        revision = update.revision
        delay = 1000
        const connection = update.connection
        if (connection) {
          window.clearTimeout(expiry)
          const ttl = Math.min(5000, Number(connection.market?.sampledAtMs ?? connection.sampledAtMs) + 5000 - Date.now())
          onConnection(ttl > 0 ? connection : null)
          if (ttl > 0) expiry = window.setTimeout(() => onConnection(null), ttl)
        }
        const equity = update.equity
        if (!equity) continue
        const ttl = Math.min(3000, Number(equity.sampledAtMs) + 3000 - Date.now())
        const sample = ttl > 0 && equity.estimateJson ? JSON.parse(decoder.decode(equity.estimateJson)) : null
        receive(sample, ttl)
      }
    } catch {
      // 流异常与正常结束都需要重新订阅。
    }
    if (signal.aborted) return
    window.clearTimeout(expiry)
    onConnection(null)
    receive(null, 0)
    retry = window.setTimeout(connect, delay)
    delay = Math.min(delay * 2, 15000)
  }

  void connect()
  return () => { controller.abort(); window.clearTimeout(expiry); window.clearTimeout(retry) }
}

export function useEquityEstimate(accountId: number, channel: ChannelCapability | null | undefined, ready: boolean, source: 'sse' | 'watch' = 'sse') {
  const supported = !!channel?.realtime_equity
  const help = channel?.equity_help
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (supported && initialPreference(accountId)))
  const connected = useLiveConnection(state => state.connected)
  const watch = useLiveConnection(state => source === 'watch' && !!state.frames[accountId]?.worker_alive)
  const [detail, setDetail] = useState<{ accountId: number; connection: Connection } | null>(null)
  const [frame, setFrame] = useState<{ accountId: number; estimate: Estimate | null; status: NonNullable<Sample>['status'] | null } | null>(null)
  const display = supported && enabled && (ready || !connected)
  useEffect(() => {
    if (!display) setFrame(null)
    if (!watch) setDetail(null)
    if (!watch && (!display || source === 'watch')) return
    // 重连期间只保留同一账户的展示值，不沿用连接状态。
    const markStale = () => setFrame(last => last?.estimate ? { ...last, status: null } : null)
    if (!ready && !watch) {
      markStale()
      return
    }
    let timer: number
    const receive = (next: Sample, ttl = 3500) => {
      window.clearTimeout(timer)
      setFrame(last => ({
        accountId,
        estimate: next?.status === 'ok' ? next : next?.status === 'refresh' ? null : last?.accountId === accountId ? last.estimate : null,
        status: next?.status ?? null,
      }))
      if (next) timer = window.setTimeout(markStale, ttl)
    }
    const unsubscribe = watch
      ? watchDetail(accountId, display && ready, connection => setDetail(connection ? { accountId, connection } : null), receive, () => setFrame(null))
      : subscribeEstimate(accountId, receive)
    return () => { window.clearTimeout(timer); unsubscribe() }
  }, [display, ready, accountId, source, watch])

  const current = display && frame?.accountId === accountId ? frame : null
  const estimate = current?.estimate?.price_basis && current.status !== 'ok' ? null : current?.estimate ?? null
  const stale = estimate && (!ready || current?.status !== 'ok')
  const waiting = display && ready && (!current?.status || current.status === 'quotes')
  const reason = current?.status === 'refresh' ? '持仓待核对' : stale ? '上次估值 · 待更新' : !ready ? '未连接'
    : estimate ? valuationNotice(estimate) : current?.status === 'quotes' ? '等待行情' : '等待估值'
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
  const watched = watch && detail?.accountId === accountId ? detail.connection : null
  return { watched, estimate, toggle, notice, estimateEnabled: supported && enabled }
}

export function displayedEquity(item: AccountDashboardItem, estimate: Estimate | null) {
  const equity = estimate ? estimate.equity : currentEquity(item)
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
