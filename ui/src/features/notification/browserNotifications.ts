import { getSystemNotificationResult } from '@/lib/api/init'
import type { AccountTrade, CurrentOrdersSnapshot } from '@/lib/api/orders'
import { getDashboard, getExecuteRecordDetail, getExecuteRecords } from '@/lib/api/accounts'
import { orderDirection } from '@/features/account/currentOrdersModel'
import { portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import { useChannelCatalogStore } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import type { RunFrame } from '@/stores/liveExec'
import type { ExecutionResultRoot, ExecutionTradeFacts } from '@/types/api'

const prefix = 'axile.browserNotifications.'
export type Scope = number | 'system'
export const preferenceKey = (scope: Scope) => prefix + scope
export const enabled = (scope: Scope) => typeof Notification !== 'undefined' && Notification.permission === 'granted' && localStorage.getItem(preferenceKey(scope)) === 'on'
export const anyEnabled = () => typeof Notification !== 'undefined' && Notification.permission === 'granted' && Object.keys(localStorage).some(key => key.startsWith(prefix) && localStorage.getItem(key) === 'on')

async function show(scope: Scope, tag: string, title: string, body: string, path: string) {
  if (!enabled(scope)) return
  const key = 'axile.shownNotifications.' + scope
  await navigator.locks.request(key, () => {
    if (!enabled(scope)) return
    const recent: string[] = JSON.parse(localStorage.getItem(key) ?? '[]')
    if (recent.includes(tag)) return
    const notification = new Notification(title, { body, tag })
    localStorage.setItem(key, JSON.stringify([...recent.slice(-99), tag]))
    notification.onclick = () => { window.focus(); window.location.assign(path); notification.close() }
  })
}

const number = (value?: number | null) => value == null ? '—' : value.toLocaleString('zh-CN', { maximumFractionDigits: 8 })
export function tradeLine(trade: ExecutionTradeFacts, unit: string) {
  return `${orderDirection(trade.direction?.split('.').at(-1) ?? '')}　${trade.symbol ?? '—'}　${number(trade.trade_volume)}${unit}（${number(trade.trade_price)}，货值 ${number(trade.trade_value)}）`
}
export function executionTrades(result: ExecutionResultRoot | undefined): ExecutionTradeFacts[] {
  if (!result || typeof result !== 'object' || Array.isArray(result)) return []
  const rows = Object.entries(result.symbol_results ?? {}).flatMap(([symbol, facts]) => {
    const orders = new Map(facts.orders?.map(order => [order.order_id, order.direction]))
    return (facts.trades ?? []).map(trade => {
      const multiplier = facts.sizing?.unit_multiplier
      const value = trade.trade_price != null && trade.trade_volume != null && multiplier != null
        ? trade.trade_price * trade.trade_volume * multiplier : null
      return { ...trade, symbol, direction: trade.direction ?? orders.get(trade.order_id) ?? String(trade.extra?.direction ?? ''), trade_value: value ?? trade.trade_value }
    })
  })
  return rows.length ? rows : result.trades ?? []
}
const labels: Record<string, string> = { SUCCEEDED: '执行成功', FAILED: '执行失败', NOOP: '无需调仓', BLOCKED: '执行受阻', PARTIAL: '部分成功' }
export async function executionNotification(frame: RunFrame) {
  const id = frame.account_id
  if (!['done', 'failed', 'terminated'].includes(frame.status) || !enabled(id)) return
  const [dashboard, records] = await Promise.all([getDashboard(), getExecuteRecords(id, { execution_id: frame.execution_id, limit: 1 })])
  const account = dashboard.data.find(row => row.account_id === id)
  const record = records.data[0]
  const detail = record?.id != null ? await getExecuteRecordDetail(id, record.id) : null
  const trades = executionTrades(detail?.result)
  const pct = account?.live_daily_return
  const change = pct == null ? '—' : `${pct > 0 ? '🔴 +' : pct < 0 ? '🟢 ' : ''}${(pct * 100).toFixed(2)}%`
  const status = frame.status === 'terminated' ? '已终止' : labels[record?.display_status ?? record?.status ?? ''] ?? (frame.status === 'failed' ? '执行失败' : '执行结束')
  const unit = portfolioQuantityUnit(useChannelCatalogStore.getState().channels ?? [], account?.market, account?.trade_channel)
  const lines = [`总权益 ${number(account?.asset_observed_at ? account.total_asset : null)} ${account?.currency ?? ''}　今日 ${change}`, ...trades.map(t => tradeLine(t, unit))]
  await show(id, frame.execution_id, `${account?.name ?? '账户 #' + id} · ${status}`, lines.join('\n'), `/accounts/${id}/executions/${encodeURIComponent(frame.execution_id)}`)
}

export interface SystemAlert { id: string; kind: string; summary?: string; time: string; account?: string; account_id?: number; execution_id?: string }
export function alertNotification(alert: SystemAlert) {
  const title = alert.kind === 'account_control.warning' ? '额度预警' : alert.kind === 'execution_timeout' ? '执行超时' : alert.kind === 'account_connection_failure' ? '账户连接故障' : '执行异常'
  const path = alert.account_id && alert.execution_id ? `/accounts/${alert.account_id}/executions/${encodeURIComponent(alert.execution_id)}` : '/?settings=alert'
  void show('system', alert.id, '🔴 ' + title, [alert.account ?? '系统告警', new Date(alert.time).toLocaleString('zh-CN')].join(' · ') + (alert.summary ? '\n' + alert.summary : ''), path).catch(console.error)
}

export async function notifyOrderChanges(id: number, previous?: CurrentOrdersSnapshot, next?: CurrentOrdersSnapshot) {
  if (!enabled(id) || !previous?.complete || !next?.complete || previous.instance_id !== next.instance_id || previous === next) return
  const key = (o: CurrentOrdersSnapshot['data'][number]) => JSON.stringify([o.symbol, o.order_id])
  const old = new Map(previous.data.map(o => [key(o), o]))
  const account = useDomainStore.getState().accounts?.find(a => a.account_id === id)
  const unit = portfolioQuantityUnit(useChannelCatalogStore.getState().channels ?? [], account?.market, account?.trade_channel)
  for (const order of next.data) {
    const last = old.get(key(order))
    if (last?.status === order.status && last.filled_volume === order.filled_volume) continue
    const tag = JSON.stringify([id, key(order), order.create_time, order.status, order.filled_volume])
    const body = `${orderDirection(order.direction)}　${order.symbol}　${number(order.volume)}${unit}（委托价 ${number(order.price)}）\n累计成交 ${number(order.filled_volume)}${unit}`
    await show(id, tag, `${account?.name ?? '账户 #' + id} · 委托${order.status}`, body, `/accounts/${id}`)
  }
}

export async function notifyTradeChanges(id: number, previous: AccountTrade[], next: AccountTrade[], unit: string) {
  if (!enabled(id)) return
  const key = (t: AccountTrade) => JSON.stringify([id, t.symbol, t.trading_day, t.order_id, t.trade_id])
  const known = new Set(previous.map(key))
  const account = useDomainStore.getState().accounts?.find(a => a.account_id === id)
  for (const trade of next) {
    if (known.has(key(trade))) continue
    const body = tradeLine({ symbol: trade.symbol, direction: trade.direction, trade_price: trade.price, trade_volume: trade.volume, trade_value: trade.amount }, unit)
    await show(id, key(trade), `${account?.name ?? '账户 #' + id} · 成交回报`, body, `/accounts/${id}`)
  }
}

export function startAlertNotifications() {
  let last: string | null | undefined
  let pending = false
  let stopped = false
  async function poll() {
    if (!enabled('system')) { last = undefined; return }
    if (pending) return
    pending = true
    try {
      const r = await getSystemNotificationResult()
      if (stopped || !enabled('system')) return
      if (last !== undefined && last !== r.finished_at && r.finished_at) {
        alertNotification({ id: r.finished_at, time: r.finished_at, kind: r.event_type ?? '', account_id: r.account_id ?? undefined,
          account: r.account_id == null ? undefined : '账户 #' + r.account_id, execution_id: r.execution_id ?? undefined })
      }
      last = r.finished_at
    } catch (error) { console.error(error) }
    finally { pending = false }
  }
  void poll()
  const timer = window.setInterval(poll, 10000)
  window.addEventListener('browser-notifications-change', poll)
  return () => { stopped = true; window.clearInterval(timer); window.removeEventListener('browser-notifications-change', poll) }
}
