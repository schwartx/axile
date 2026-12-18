import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useState } from 'react'
import { create } from 'zustand'
import { subscribeEstimate, valuationNotice, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import { displayActivity, displayOrder, type AccountActivity, type CurrentOrdersSnapshot } from '@/lib/api/orders'
import type { AccountAssets } from '@/types/api'
import { watchAccount, decode, type AccountUpdate } from '@/lib/api/runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import type { AccountDashboardItem, ChannelCapability } from '@/types/api'

const usePreferences = create<Record<number, boolean>>(() => ({}))

function initialPreference(accountId: number) {
  try { return localStorage.getItem(`axile:equity-estimate:${accountId}`) !== 'false' } catch { return true }
}

export type Scope = { assets?: boolean; activitySymbol?: string; activityLimit?: number }
export type Ledger = {
  connection?: AccountUpdate['connection']
  accountId: number; ready: boolean; assets?: AccountAssets; orders: CurrentOrdersSnapshot | null
  activity: AccountActivity | null; scope: Scope; execution?: AccountUpdate['execution']; quota?: AccountUpdate['quota']
}

function watchLedger(accountId: number, scope: Scope, equityEnabled: boolean, publish: (value: Ledger | null) => void, receive: (sample: Sample, ttl: number) => void, reset: () => void) {
  const controller = new AbortController()
  const { signal } = controller
  let expiry: number | undefined
  let retry: number | undefined
  let delay = 1000

  async function connect() {
    let instance: string | undefined
    let revision = -1n
    let previousOrders: CurrentOrdersSnapshot | null = null
    try {
      for await (const update of watchAccount(accountId, { equity: equityEnabled, ...scope }, signal)) {
        if (signal.aborted) return
        if (update.reset || instance !== update.instanceId) {
          instance = update.instanceId
          previousOrders = null
          reset()
        } else if (update.revision <= revision) continue
        revision = update.revision
        window.clearTimeout(expiry)
        const remaining = Math.min(5000, Number(update.connection?.sampledAtMs ?? 0) + 5000 - Date.now())
        if (remaining <= 0) { publish(null); reset(); continue }
        const market = update.connection?.market
        if (market && Number(market.sampledAtMs) + 5000 <= Date.now()) market.status = 'unavailable'
        const ready = !!update.connection?.ready
        let orders = ready && update.currentOrdersJson ? decode<CurrentOrdersSnapshot>(update.currentOrdersJson) : null
        if (orders && previousOrders && orders.instance_id === previousOrders.instance_id
          && (orders.version ?? 0) < (previousOrders.version ?? 0)) orders = previousOrders
        else if (orders) orders.data = orders.data.map(displayOrder)
        previousOrders = orders
        publish({ accountId, connection: update.connection, ready, scope, orders, execution: update.execution, quota: update.quota,
          assets: ready && update.assetsJson ? decode<AccountAssets>(update.assetsJson) : undefined,
          activity: ready && update.activityJson ? displayActivity(update.activityJson) : null })
        expiry = window.setTimeout(() => { publish(null); reset() }, remaining)
        delay = 1000
        if (!ready) reset()
        const equity = update.equity
        if (!equity) continue
        const ttl = Math.min(3000, Number(equity.sampledAtMs) + 3000 - Date.now())
        const sample = ttl > 0 && equity.estimateJson ? decode<Sample>(equity.estimateJson) : null
        if (ready) receive(sample, ttl)
      }
    } catch {
      // 流异常与正常结束都需要重新订阅。
    }
    if (signal.aborted) return
    window.clearTimeout(expiry)
    publish(null)
    reset()
    retry = window.setTimeout(connect, delay)
    delay = Math.min(delay * 2, 15000)
  }

  void connect()
  return () => { publish(null); reset(); controller.abort(); window.clearTimeout(expiry); window.clearTimeout(retry) }
}

export function useExecutionOrders(accountId: number, active: boolean) {
  const [ledger, publish] = useState<Ledger | null>(null)
  useEffect(() => {
    if (!active || accountId <= 0) return
    return watchLedger(accountId, { assets: false }, false, publish, () => {}, () => {})
  }, [accountId, active])
  return active && ledger?.accountId === accountId ? ledger.orders : null
}

export function useEquityEstimate(accountId: number, channel: ChannelCapability | null | undefined, ready: boolean, scope?: Scope) {
  const supported = !!channel?.realtime_equity
  const help = channel?.equity_help
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (supported && initialPreference(accountId)))
  const connected = useLiveConnection(state => state.connected)
  const [frame, setFrame] = useState<{ accountId: number; estimate: Estimate | null; status: NonNullable<Sample>['status'] | null } | null>(null)
  const [ledger, publish] = useState<Ledger | null>(null)
  const currentLedger = ledger?.accountId === accountId ? ledger : null
  if (scope) ready = !!currentLedger?.ready
  const display = supported && enabled && (!!scope || ready || !connected)
  const subscribeReady = !!scope || ready
  useEffect(() => {
    if (!display && !scope) {
      setFrame(null)
      return
    }
    // 重连期间只保留同一账户的展示值，不沿用连接状态。
    const markStale = () => setFrame(last => last?.estimate ? { ...last, status: null } : null)
    if (!subscribeReady) {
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
    const unsubscribe = scope
      ? watchLedger(accountId, scope, display, publish, receive, () => setFrame(null))
      : subscribeEstimate(accountId, receive)
    return () => { window.clearTimeout(timer); unsubscribe() }
  }, [display, subscribeReady, accountId, scope])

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
  return { ledger: currentLedger, estimate, toggle, notice, estimateEnabled: supported && enabled }
}

export function displayedEquity(item: AccountDashboardItem, estimate: Estimate | null, confirmed?: number | null) {
  const equity = estimate ? estimate.equity : confirmed === undefined ? currentEquity(item) : confirmed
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
