import type { AccountActivity, CurrentOrder, OperationFailure } from '@/lib/api/orders'
import { operationName as controlOperationName } from '@/features/account/controlPreferences'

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

function operationName(operation: string): string {
  switch (operation) {
    case 'place_order': return '下单'
    case 'cancel_order': return '撤单'
    case 'query_order': return '查询委托'
    default: return controlOperationName(operation) || '未知操作'
  }
}

function operationResult(event: OperationFailure): string {
  const name = operationName(event.operation)
  if (event.outcome === 'blocked') return `${name}请求未发送`
  if (event.outcome === 'rejected') return `${name}被拒绝`
  return `${name}失败 / 待确认`
}

export function operationEvents(data: AccountActivity): ActivityEvent[] {
  return data.failures.map((event: OperationFailure): ActivityEvent => ({
    key: `failure:${event.eventId}`, time: event.time, symbol: event.symbol, orderId: event.orderId ?? null,
    label: operationResult(event),
    message: event.message, warning: true, operation: operationName(event.operation),
  })).sort((a, b) => (b.time ?? '').localeCompare(a.time ?? '') || a.key.localeCompare(b.key))
}
