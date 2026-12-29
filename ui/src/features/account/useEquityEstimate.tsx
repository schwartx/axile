import { type AccountAssets, WatchRequest_Topic as Topic } from '@/lib/api/runtime/account_pb'
import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useMemo, useState } from 'react'
import { create } from 'zustand'
import { valuationNotice, type Estimate } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import { displayActivity, displayOrder, type AccountActivity, type CurrentOrdersSnapshot } from '@/lib/api/orders'
import { subscribeAccount, type AccountUpdate } from '@/lib/api/runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import type { AccountOverview, BrokerCapability } from '@/types/api'

const usePreferences = create<Record<number, boolean>>(() => ({}))

function initialPreference(accountId: number) {
  try { return localStorage.getItem(`axile:equity-estimate:${accountId}`) !== 'false' } catch { return true }
}

export type Scope = { activitySymbol?: string; activityLimit?: number }
export type Ledger = {
  accountId: number; ready: boolean; assets?: AccountAssets; orders: CurrentOrdersSnapshot | null
  activity: AccountActivity | null; scope: Scope
}

function useOrders(accountId: number, active: boolean) {
  const [frame, setFrame] = useState<AccountUpdate | null>(null)
  useEffect(() => {
    setFrame(null)
    if (active && accountId > 0) return subscribeAccount(accountId, { topic: Topic.ORDERS }, setFrame)
  }, [accountId, active])
  return active && frame && Number(frame.accountId) === accountId ? frame : null
}

function ordersOf(frame: AccountUpdate | null) {
  if (!frame?.currentOrders) return null
  const orders = frame.currentOrders
  return { ...orders, data: orders.data.map(displayOrder) }
}

export function useExecutionOrders(accountId: number, active: boolean) {
  const frame = useOrders(accountId, active)
  return useMemo(() => ordersOf(frame), [frame])
}

function useLedger(accountId: number, scope?: Scope, assets?: AccountOverview['ledger']): Ledger | null {
  const orders = useOrders(accountId, !!scope)
  const [record, setRecord] = useState<{ scope: Scope; update: AccountUpdate } | null>(null)
  const data = useMemo(() => ordersOf(orders), [orders])
  const symbol = scope?.activitySymbol
  const limit = scope?.activityLimit
  useEffect(() => {
    setRecord(null)
    if (symbol !== undefined) return subscribeAccount(accountId, {
      topic: Topic.ACTIVITY, activitySymbol: symbol, activityLimit: limit,
    }, update => setRecord(update ? { scope: { activitySymbol: symbol, activityLimit: limit }, update } : null))
  }, [accountId, symbol, limit])
  const activity = record?.update ?? null
  const rows = useMemo(() => activity?.activity ? displayActivity(activity.activity) : null, [activity])
  if (!orders || !scope) return null
  const ready = !!data
  const same = (frame?: Pick<AccountUpdate, 'instanceId' | 'generation'> | null) => ready && frame?.instanceId === orders.instanceId && frame.generation === orders.generation
  return { accountId, scope: record?.scope ?? {}, ready, orders: data,
    assets: same(assets) ? assets?.assets : undefined,
    activity: same(activity) ? rows : null }
}

export function useEquityEstimate(accountId: number, broker: BrokerCapability | null | undefined, ready: boolean, scope?: Scope, assets?: AccountOverview['ledger']) {
  const supported = !!broker?.realtime_equity
  const help = broker?.equity_help
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (supported && initialPreference(accountId)))
  const connected = useLiveConnection(state => state.connected)
  const [frame, setFrame] = useState<{ accountId: number; estimate: Estimate | null; status: Estimate['status'] | null } | null>(null)
  const currentLedger = useLedger(accountId, scope, assets)
  if (scope) ready = !!currentLedger?.ready
  const display = supported && enabled && (!!scope || ready || !connected)
  useEffect(() => {
    if (!display || !ready) {
      setFrame(null)
      return
    }
    return subscribeAccount(accountId, { topic: Topic.ESTIMATE }, update => {
      const estimate = update?.equity?.estimate
      const next = estimate ?? null
      setFrame({
        accountId,
        estimate: next?.status === 'ok' ? next : null,
        status: next?.status ?? null,
      })
    })
  }, [display, ready, accountId])

  const current = display && frame?.accountId === accountId ? frame : null
  const estimate = ready ? current?.estimate ?? null : null
  const waiting = display && ready && (!current?.status || current.status === 'quotes')
  const reason = current?.status === 'refresh' ? '持仓待核对' : !ready ? '未连接'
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

export function displayedEquity(item: AccountOverview, estimate: Estimate | null, confirmed?: number | null) {
  const equity = estimate ? estimate.equity ?? null : confirmed === undefined ? currentEquity(item) : confirmed
  const daily = item.live_daily_pnl
  const now = new Date()
  const today = shanghaiDay(now.toISOString())
  const day = item.market === 'cn_futures' && item.ledger?.assets?.tradingDay
  const current = (at: string) => {
    if (!day) return shanghaiDay(at) === today
    // 柜台交易日跨自然日，周五夜盘可持续至周一日盘。
    const trading = day.replaceAll('-', '')
    const local = today.replaceAll('-', '')
    const observed = shanghaiDay(at).replaceAll('-', '')
    return observed <= trading && (local < trading || (local === trading && (now.getUTCHours() + 8) % 24 < 20))
  }
  if (equity == null || !daily || !item.asset_observed_at || !current(item.asset_observed_at)
    || (estimate && !current(estimate.observedAt))) {
    return { equity, pnl: null }
  }
  // 观测时的盈亏已扣除净入金，实时估值只补上此后的权益变动。
  const amount = daily.amount + (equity - item.total_asset)
  return { equity, pnl: { amount, pct: amount / daily.capital * 100 } }
}
