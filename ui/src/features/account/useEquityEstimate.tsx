import { subscribeAccount } from '@/lib/api/fleet'
import { WatchRequest_Topic as Topic } from '@/lib/api/runtime/account_pb'
import { CircleHelp } from 'lucide-react'
import { useEffect, useId, useMemo, useState } from 'react'
import { create } from 'zustand'
import { valuationNotice, type Estimate, type Sample } from '@/features/account/equityStream'
import { AccessibilitySwitch } from '@/components/ui/AccessibilitySwitch'
import { Tooltip } from '@/components/ui/Tooltip'
import { currentEquity } from '@/features/dashboard/performance'
import { shanghaiDay } from '@/features/history/costs'
import { displayActivity, displayOrder, type AccountActivity, type CurrentOrdersSnapshot } from '@/lib/api/orders'
import type { AccountAssets } from '@/types/api'
import { decode, type AccountUpdate } from '@/lib/api/runtime'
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
  if (!frame?.connection?.ready || !frame.currentOrdersJson) return null
  const orders = decode<CurrentOrdersSnapshot>(frame.currentOrdersJson)
  orders.data = orders.data.map(displayOrder)
  return orders
}

export function useExecutionOrders(accountId: number, active: boolean) {
  const frame = useOrders(accountId, active)
  return useMemo(() => ordersOf(frame), [frame])
}

function useLedger(accountId: number, scope?: Scope): Ledger | null {
  const orders = useOrders(accountId, !!scope)
  const [assets, setAssets] = useState<AccountUpdate | null>(null)
  const [record, setRecord] = useState<{ scope: Scope; update: AccountUpdate } | null>(null)
  const data = useMemo(() => ordersOf(orders), [orders])
  const includeAssets = !!scope && scope.assets !== false
  const symbol = scope?.activitySymbol
  const limit = scope?.activityLimit
  useEffect(() => {
    setAssets(null)
    if (includeAssets) return subscribeAccount(accountId, { topic: Topic.ASSETS }, setAssets)
  }, [accountId, includeAssets])
  useEffect(() => {
    setRecord(null)
    if (symbol !== undefined) return subscribeAccount(accountId, {
      topic: Topic.ACTIVITY, activitySymbol: symbol, activityLimit: limit,
    }, update => setRecord(update ? { scope: { activitySymbol: symbol, activityLimit: limit }, update } : null))
  }, [accountId, symbol, limit])
  const activity = record?.update ?? null
  const rows = useMemo(() => activity?.activityJson ? displayActivity(activity.activityJson) : null, [activity])
  const positions = useMemo(() => assets?.assetsJson ? decode<AccountAssets>(assets.assetsJson) : undefined, [assets])
  if (!orders || !scope) return null
  const ready = !!orders.connection?.ready
  const same = (frame: AccountUpdate | null) => ready && frame?.instanceId === orders.instanceId && frame.connection?.ready
  return { accountId, scope: record?.scope ?? {}, ready, connection: orders.connection, orders: data,
    assets: same(assets) ? positions : undefined,
    activity: same(activity) ? rows : null }
}

export function useEquityEstimate(accountId: number, channel: ChannelCapability | null | undefined, ready: boolean, scope?: Scope) {
  const supported = !!channel?.realtime_equity
  const help = channel?.equity_help
  const id = useId()
  const enabled = usePreferences(state => state[accountId] ?? (supported && initialPreference(accountId)))
  const connected = useLiveConnection(state => state.connected)
  const [frame, setFrame] = useState<{ accountId: number; estimate: Estimate | null; status: NonNullable<Sample>['status'] | null } | null>(null)
  const currentLedger = useLedger(accountId, scope)
  if (scope) ready = !!currentLedger?.ready
  const display = supported && enabled && (!!scope || ready || !connected)
  useEffect(() => {
    if (!display || !ready) {
      setFrame(null)
      return
    }
    return subscribeAccount(accountId, { topic: Topic.ESTIMATE }, update => {
      const bytes = update?.equity?.estimateJson
      const next = bytes ? decode<Sample>(bytes) : null
      setFrame(last => ({
        accountId,
        estimate: next?.status === 'ok' ? next : next?.status === 'refresh' ? null : last?.accountId === accountId ? last.estimate : null,
        status: next?.status ?? null,
      }))
    })
  }, [display, ready, accountId])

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
