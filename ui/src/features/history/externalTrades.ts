import { shanghaiTime } from './costs'
import type { RepairTrade } from '@/lib/api/performance'

export function tradeAction(t: Pick<RepairTrade, 'direction' | 'offset'>) {
  const offset = ({ '0': '开', '1': '平', '2': '强平', '3': '平今', '4': '平昨', '5': '强减', '6': '本地强平' } as Record<string, string>)[t.offset]
  return (t.direction === 'BUY' ? '买' : '卖') + (offset ?? t.offset)
}

type Order = { time: number; fills: RepairTrade[] }
export type ExternalMarker = { x: number; y: number; key: string; orders: Order[] }

// 柜台委托号按交易日、交易所和合约区分。旧补录缺少委托号时逐笔保留。
export function externalMarkers(trades: RepairTrade[] | undefined, project: (time: number) => { x: number; y: number } | null, symbol?: string) {
  const orders = new Map<string, Order>()
  for (const t of trades ?? []) {
    if (t.settlement_day) continue
    if (symbol && t.symbol !== symbol) continue
    const key = t.order_sys_id ? t.key.slice(0, t.key.lastIndexOf(':')) + ':order:' + t.order_sys_id : t.key
    const order = orders.get(key)
    if (order) order.fills.push(t)
    else orders.set(key, { time: shanghaiTime(t.time), fills: [t] })
  }
  const markers: ExternalMarker[] = []
  for (const [key, order] of orders) {
    const point = project(order.time)
    if (!point) continue
    // 缩小时重叠的点击区域共用入口，浮层内仍逐委托列出。
    const last = markers.at(-1)
    if (last && Math.abs(last.x - point.x) < 24 && Math.abs(last.y - point.y) < 24) last.orders.push(order)
    else markers.push({ ...point, key, orders: [order] })
  }
  return markers
}
