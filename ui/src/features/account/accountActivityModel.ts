import type { AccountActivity, CurrentOrder, OperationFailure } from '@/lib/api/orders'
import { operationName as controlOperationName } from '@/features/account/controlPreferences'
import { shanghaiTime } from '@/features/account/executionValues'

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
    case 'query_account': return '查询资金'
    case 'query_positions': return '查询持仓'
    case 'query_trades': return '查询成交'
    default: return controlOperationName(operation) || '其他操作'
  }
}

export function operationEvents(data: AccountActivity): ActivityEvent[] {
  const timestamp = (event: ActivityEvent) => (event.time && shanghaiTime(event.time)) || 0
  return data.failures.map((event: OperationFailure): ActivityEvent => {
    const operation = operationName(event.operation)
    const result = event.outcome === 'blocked' ? '未发送' : event.outcome === 'rejected' ? '被拒绝' : '结果待确认'
    return {
      key: `failure:${event.eventId}`, time: event.time, symbol: event.symbol, orderId: event.orderId ?? null,
      label: operation + result, message: event.message, warning: true, operation,
    }
  }).sort((a, b) => timestamp(b) - timestamp(a) || a.key.localeCompare(b.key))
}
