import type { AccountActivity, LiveOrder, LiveTrade, OrderSnapshot } from './runtime/account_pb'
import type { Field } from './runtime/quota_pb'
import { command } from '@/lib/api/runtime'
import { unpackObject } from './fields'

export type { AccountActivity, CancelReceipt, OperationFailure } from './runtime/account_pb'
export type CurrentOrder = LiveOrder & { attributes?: Record<string, string | number | boolean> }
export type CurrentOrdersSnapshot = OrderSnapshot
export type AccountTrade = LiveTrade & {
  attributes?: Record<string, string>
  exchange_trade_id?: string
  amount?: number | null
  cost?: number | null
  realized_pnl?: number | null
  is_maker?: boolean | null
}

export function brokerFields(raw: string | Field | undefined): Record<string, unknown> {
  if (raw && typeof raw === 'object') return raw.kind.case === 'object' ? unpackObject(raw.kind.value) : {}
  if (typeof raw !== 'string' || !raw) return {}
  try {
    const value: unknown = JSON.parse(raw)
    if (value && typeof value === 'object' && !Array.isArray(value)) return value as Record<string, unknown>
  } catch {
    // 展示报文损坏时仍要保留委托状态和撤单入口。
  }
  return {}
}

export interface AccountAssetRefresh {
  status: 'updated' | 'pending' | 'failed'
  message?: string | null
}

export function cancelCurrentOrder(accountId: number, order: CurrentOrder, commandId: string, instanceId: string) {
  return command(accountId, 'cancelOrder', { commandId, instanceId, order: { orderId: order.orderId, symbol: order.symbol } })
}

function scalar(value: unknown) {
  if (typeof value === 'number' && Number.isFinite(value) && Math.abs(value) < Number.MAX_VALUE) return value
  if (typeof value === 'string' && value.trim()) return value
  return null
}

function numeric(value: unknown) {
  const field = scalar(value)
  if (field == null) return null
  const n = Number(field)
  return Number.isFinite(n) && Math.abs(n) < Number.MAX_VALUE ? n : null
}

export function displayOrder(order: CurrentOrder): CurrentOrder {
  const fields = brokerFields(order.raw)
  const attributes: NonNullable<CurrentOrder['attributes']> = {}
  for (const [key, value] of Object.entries(fields)) {
    if (Object.hasOwn(order.nativeIdentity, key)) continue
    if (typeof value === 'boolean') attributes[key] = value
    else if (scalar(value) != null) attributes[key] = String(value)
  }
  for (const key of ['min_volume', 'stop_price', 'filled_amount', 'value', 'percent', 'target_volume', 'target_value', 'target_percent', 'cum_quote', 'activate_price', 'price_rate']) {
    const value = numeric(fields[key])
    if (value == null) delete attributes[key]
    else attributes[key] = value
  }
  if (order.positionSide) attributes.position_side = order.positionSide
  if (order.nativeIdentity.trading_day) attributes.trading_day = order.nativeIdentity.trading_day
  const reason = [fields.error_msg, fields.ord_rej_reason_detail, fields.cancel_reason, fields.status_msg].find(v => typeof v === 'string' && v)
  return { ...order, attributes, reason: order.reason || (typeof reason === 'string' ? reason : undefined) }
}

function displayTrade(trade: AccountTrade): AccountTrade {
  const fields = brokerFields(trade.raw)
  const attributes: Record<string, string> = {}
  for (const [key, value] of Object.entries(fields)) {
    if (scalar(value) != null) attributes[key] = String(value)
  }
  if (trade.nativeSymbol) attributes.native_symbol = trade.nativeSymbol
  if (trade.exchangeOrderId) attributes.exchange_order_id = trade.exchangeOrderId
  if (trade.orderSysId) attributes.order_sys_id = trade.orderSysId
  if (trade.exchangeId) attributes.exchange_id = trade.exchangeId
  if (trade.clientOrderId) attributes.client_order_id = trade.clientOrderId
  return { ...trade, attributes, exchange_trade_id: attributes.exchange_trade_id,
    amount: numeric(fields.amount), cost: numeric(fields.cost), realized_pnl: numeric(fields.realized_pnl),
    is_maker: typeof fields.is_maker === 'boolean' ? fields.is_maker : null }
}

export function displayActivity(activity: AccountActivity): AccountActivity {
  return { ...activity, orders: activity.orders.map(displayOrder), endedOrders: activity.endedOrders.map(displayOrder), trades: activity.trades.map(displayTrade) }
}
