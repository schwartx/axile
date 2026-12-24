import type { AccountActivity, LiveOrder, LiveTrade, OrderSnapshot } from './runtime/account_pb'
import { command } from '@/lib/api/runtime'

export type { AccountActivity, CancelReceipt, OperationFailure } from './runtime/account_pb'
export type CurrentOrder = LiveOrder & { attributes?: Record<string, string | number | boolean> }
export type CurrentOrdersSnapshot = OrderSnapshot
export type AccountTrade = LiveTrade & {
  attributes?: Record<string, string>
}

export interface AccountAssetRefresh {
  status: 'updated' | 'pending' | 'failed'
  message?: string | null
}

export function cancelCurrentOrder(accountId: number, order: CurrentOrder, commandId: string, instanceId: string) {
  return command(accountId, 'cancelOrder', { commandId, instanceId, order: { orderId: order.orderId, symbol: order.symbol } })
}

export function displayOrder(order: CurrentOrder): CurrentOrder {
  const attributes: NonNullable<CurrentOrder['attributes']> = {}
  if (order.positionSide) attributes.position_side = order.positionSide
  if (order.nativeIdentity.trading_day) attributes.trading_day = order.nativeIdentity.trading_day
  return { ...order, attributes }
}

function displayTrade(trade: AccountTrade): AccountTrade {
  const attributes: Record<string, string> = {}
  if (trade.nativeSymbol) attributes.native_symbol = trade.nativeSymbol
  if (trade.exchangeOrderId) attributes.exchange_order_id = trade.exchangeOrderId
  if (trade.orderSysId) attributes.order_sys_id = trade.orderSysId
  if (trade.exchangeId) attributes.exchange_id = trade.exchangeId
  if (trade.clientOrderId) attributes.client_order_id = trade.clientOrderId
  return { ...trade, attributes }
}

export function displayActivity(activity: AccountActivity): AccountActivity {
  return { ...activity, orders: activity.orders.map(displayOrder), endedOrders: activity.endedOrders.map(displayOrder), trades: activity.trades.map(displayTrade) }
}
