import type { AccountActivity, CurrentOrder, OperationFailure } from '@/lib/api/orders'

export type ActivityTab = 'positions' | 'trades' | 'orders' | 'pending' | 'failures' | 'operations'

export interface ActivityEvent {
  key: string
  time: string | null
  symbol: string
  orderId: string | null
  label: string
  message: string
  warning: boolean
  operation: string
}

export function endedActivityOrders(data: AccountActivity): CurrentOrder[] {
  return (data.endedOrders ?? data.orders).filter(order => ['已撤销', '已拒绝', '已过期'].includes(order.status))
    .sort((a, b) => (b.createTime ?? '').localeCompare(a.createTime ?? '') || a.orderId.localeCompare(b.orderId))
}

export function operationEvents(data: AccountActivity): ActivityEvent[] {
  return data.failures.map((event: OperationFailure): ActivityEvent => ({
    key: `failure:${event.eventId}`, time: event.time, symbol: event.symbol, orderId: event.orderId ?? null,
    label: event.outcome === 'rejected' ? (event.operation === 'cancel_order' ? '撤单被拒绝' : '下单被拒绝') : event.operation === 'cancel_order' ? '撤单失败 / 待确认' : '下单失败 / 待确认',
    message: event.message, warning: true, operation: event.operation === 'cancel_order' ? '撤单' : event.operation === 'place_order' ? '下单' : event.operation,
  })).sort((a, b) => (b.time ?? '').localeCompare(a.time ?? '') || a.key.localeCompare(b.key))
}
