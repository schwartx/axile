import type { ExecOrder, ExecTrade } from '@/types/api'

const dict = (v: unknown): Record<string, unknown> => v && typeof v === 'object' ? v as Record<string, unknown> : {}
const num = (v: unknown): number | null => typeof v === 'number' && Number.isFinite(v) ? v : null
const identifier = (v: unknown) => typeof v === 'string' && v.trim() ? v : typeof v === 'number' && Number.isSafeInteger(v) ? String(v) : ''

export function isTerminalOrderStatus(status: unknown): boolean {
  return typeof status === 'string' && ['已成交', '已撤销', '已拒绝', '已过期'].includes(status)
}

function rawTrade(trade: Record<string, unknown>, sizing: Record<string, unknown>, fallback: unknown): ExecTrade {
  const legacy = dict(trade.extra)
  const asset = trade.commission_asset ?? legacy.commission_asset
  const fx = trade.value_conversion ?? sizing.value_conversion ?? fallback
  const conversion = dict(fx)
  const rate = num(conversion.rate)
  const multiple = num(sizing.unit_multiplier ?? legacy.multiplier)
  const price = num(trade.trade_price), volume = num(trade.trade_volume)
  const native = price != null && price > 0 && volume != null && volume > 0 && multiple != null && multiple > 0
    ? num(price * volume * multiple) : null
  const value = fx == null ? native
    : native != null && rate != null && rate > 0 ? num(native * rate) : null
  return { price, volume,
    value, native_value: native, time: typeof trade.trade_time === 'string' ? trade.trade_time : null,
    price_currency: typeof conversion.price_currency === 'string' ? conversion.price_currency : null,
    value_currency: typeof conversion.value_currency === 'string' ? conversion.value_currency : null,
    fee: num(trade.commission ?? legacy.commission), fee_asset: typeof asset === 'string' ? asset : null }
}

/** 把结果中的原始订单和成交关联为详情证据，不推断未知订单状态。 */
export function recordOrders(result: Record<string, unknown>, evidence: ExecOrder[] = []): ExecOrder[] {
  if (!Array.isArray(result.orders) || !result.orders.length) {
    return evidence.map(row => Array.isArray(row.trades) ? row : { ...row, trades: [] })
  }
  // 只在当前品种内按唯一委托号关联。原始订单记录收尾时刻，对账还可包括之后的成交。
  const confirmed = new Map<string, ExecOrder | null>()
  for (const row of evidence) {
    const id = identifier(row.order_id)
    if (id) confirmed.set(id, confirmed.has(id) ? null : row)
  }
  const orders = result.orders.map(dict)
  const seen = new Map<string, unknown>()
  const ambiguous = new Set<string>()
  for (const order of orders) {
    const id = identifier(order.order_id)
    if (seen.has(id)) ambiguous.add(id)
    seen.set(id, order.value_conversion)
  }
  const trades = new Map<string, ExecTrade[]>()
  for (const trade of Array.isArray(result.trades) ? result.trades.map(dict) : []) {
    const id = identifier(trade.order_id)
    if (!id || ambiguous.has(id) || !seen.has(id)) continue
    if (result.symbol && trade.symbol && trade.symbol !== result.symbol) continue
    const list = trades.get(id) ?? []
    list.push(rawTrade(trade, dict(result.sizing), seen.get(id)))
    trades.set(id, list)
  }
  return orders.map(order => {
    const id = identifier(order.order_id)
    const extra = dict(order.extra)
    const clientId = [order.client_order_id, extra.client_order_id, extra.cl_ord_id]
      .find((v): v is string => typeof v === 'string' && !!v.trim()) ?? null
    const direction = String(order.direction ?? '').split('.').at(-1)
    const side = direction === '买入' || direction === 'BUY' ? 'buy' : direction === '卖出' || direction === 'SELL' ? 'sell' : 'none'
    const row = !ambiguous.has(id) && confirmed.get(id)
    const originalFill = num(order.filled_volume)
    if (row && (!clientId || !row.client_order_id || row.client_order_id === clientId)
      && row.side === side && row.volume === num(order.volume)
      && (!isTerminalOrderStatus(order.status) || row.status === order.status)
      && (row.trades?.length ?? 0) >= (trades.get(id)?.length ?? 0)
      && (originalFill == null || row.filled_volume != null && row.filled_volume >= originalFill)) {
      return { ...row, client_order_id: clientId ?? row.client_order_id,
        trades: Array.isArray(row.trades) ? row.trades : trades.get(id) ?? [],
        snapshot_filled_volume: originalFill != null && row.filled_volume !== originalFill ? originalFill : null }
    }
    return {
      order_id: id, side,
      order_type: String(order.order_type ?? ''), price: num(order.price), avg_price: num(order.avg_price),
      volume: num(order.volume), filled_volume: originalFill, status: String(order.status ?? ''),
      client_order_id: clientId,
      trades: trades.get(id) ?? [],
    }
  })
}
