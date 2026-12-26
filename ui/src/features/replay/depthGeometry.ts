import { currentReplayQuote, defaultReplayPriceView, replayOnBookOrder, replayPriceY, replayQuoteEnd, type ReplayChartLayout, type ReplayPriceView } from '@/features/replay/chartGeometry'
import type { ReplayGap, ReplayLevel, ReplayOrder, ReplayProjection, ReplayQuote, ReplayTrade } from '@/features/replay/types'

export interface RecordedDepthLevel extends ReplayLevel { side: '买' | '卖'; rank: number | null }

/** 只为真实观察到的报价编号；零量保留显示，不当作有效最优价。 */
export function recordedDepth(quote: ReplayQuote | null): RecordedDepthLevel[] {
  if (!quote) return []
  return (['买', '卖'] as const).flatMap(side => {
    let rank = 0
    return [...(side === '买' ? quote.bids : quote.asks)].sort((a, b) => side === '买' ? b.price - a.price : a.price - b.price)
      .map(level => ({ ...level, side, rank: level.quantity === 0 ? null : ++rank }))
  })
}

export function replayBestLevel(quote: ReplayQuote, side: '买' | '卖'): RecordedDepthLevel | undefined {
  let best: ReplayLevel | undefined
  for (const level of side === '买' ? quote.bids : quote.asks) {
    if (level.quantity === 0) continue
    if (!best || (side === '买' ? level.price > best.price : level.price < best.price)) best = level
  }
  return best ? { ...best, side, rank: 1 } : undefined
}

/** 快照的有效区间和买卖一档只随录制变化；保留空行，避免跨无效报价连线。 */
export function replayBestQuotes(quotes: ReplayQuote[], gaps: ReplayGap[], through: number) {
  return quotes.map((quote, index) => {
    const next = quotes[index + 1]
    const valid = currentReplayQuote(quote, quote.time_us, gaps)
    const end = valid ? replayQuoteEnd(quote, next?.time_us ?? through, through, gaps) : quote.time_us
    return {
      time_us: quote.time_us, end,
      bid: valid ? replayBestLevel(quote, '买')?.price : undefined,
      ask: valid ? replayBestLevel(quote, '卖')?.price : undefined,
      join: next != null && end === next.time_us && quote.recording_id === next.recording_id,
    }
  })
}

export function replayObservedPriceView(quotes: ReplayQuote[], orders: ReplayOrder[], trades: ReplayTrade[], tick?: number | null): ReplayPriceView | null {
  const prices = new Set<number>()
  for (const quote of quotes) for (const level of [...quote.bids, ...quote.asks]) if (Number.isFinite(level.price) && level.price > 0) prices.add(level.price)
  for (const row of [...orders, ...trades]) if (row.price != null && Number.isFinite(row.price) && row.price > 0) prices.add(row.price)
  const levels = [...prices].map(price => ({ price, quantity: null }))
  return levels.length ? defaultReplayPriceView({ bids: levels, asks: [] }, [], tick) : null
}

export interface ReplayDepthBucket {
  minPrice: number; maxPrice: number; y: number; labelY: number
  levels: RecordedDepthLevel[]; orders: ReplayOrder[]
  quantity: number | null; unknown: boolean
}

export function replayDepthOrderGroups(orders: ReplayOrder[]) {
  return (['BUY', 'SELL', null] as const).map(direction => ({
    direction, label: direction === 'BUY' ? '买' : direction === 'SELL' ? '卖' : '方向未知',
    orders: orders.filter(order => (order.direction === 'BUY' || order.direction === 'SELL' ? order.direction : null) === direction),
  })).filter(group => group.orders.length)
}

function depthPriceRows(levels: RecordedDepthLevel[], orders: ReplayOrder[], view: ReplayPriceView) {
  const prices = new Map<number, { levels: RecordedDepthLevel[]; orders: ReplayOrder[] }>()
  const atPrice = (price: number) => {
    const row = prices.get(price) ?? { levels: [], orders: [] }
    prices.set(price, row)
    return row
  }
  for (const level of levels) if (level.price >= view.min && level.price <= view.max) atPrice(level.price).levels.push(level)
  for (const order of orders) if (order.price != null && order.price >= view.min && order.price <= view.max) atPrice(order.price).orders.push(order)
  return prices
}

function positionDepthLabels(buckets: ReplayDepthBucket[], gap: number, layout: ReplayChartLayout) {
  for (let index = 0; index < buckets.length; index++) buckets[index].labelY = Math.max(layout.top + gap / 2, buckets[index].y, (buckets[index - 1]?.labelY ?? layout.top - gap / 2) + gap)
  for (let index = buckets.length - 1; index >= 0; index--) buckets[index].labelY = Math.min(buckets[index].labelY, index === buckets.length - 1 ? layout.bottom - gap / 2 : buckets[index + 1].labelY - gap)
}

/** 每个真实价格独立显示；引导位置保留对应价格坐标。 */
export function replayDepthBuckets(levels: RecordedDepthLevel[], orders: ReplayOrder[], view: ReplayPriceView, layout: ReplayChartLayout): ReplayDepthBucket[] {
  const rows = [...depthPriceRows(levels, orders, view)].sort(([a], [b]) => b - a)
  const buckets = rows.map(([price, row]) => {
    const quantities = row.levels.flatMap(level => level.quantity == null ? [] : [level.quantity])
    const y = replayPriceY(price, view, layout)
    return { minPrice: price, maxPrice: price, y, labelY: y, ...row,
      quantity: quantities.length ? Math.max(...quantities) : null, unknown: row.levels.some(level => level.quantity == null) }
  })
  const top = Math.max(28, layout.top)
  const gap = Math.min(18, (layout.bottom - top) / Math.max(1, buckets.length))
  positionDepthLabels(buckets, gap, { ...layout, top })
  return buckets
}

function recordedPriceRange(price: number, levels: RecordedDepthLevel[], side: '买' | '卖'): string {
  const own = levels.filter(level => level.side === side)
  if (!own.length) return `未录到${side}方价位`
  const prices = own.map(level => level.price)
  return price > Math.max(...prices) ? `高于已录${side}价区间` : price < Math.min(...prices) ? `低于已录${side}价区间` : '已录价位之间，未录到同价档'
}

export function replayOrderBookPosition(order: ReplayOrder, quote: ReplayQuote | null): string {
  if (order.price == null || !quote || !['BUY', 'SELL'].includes(order.direction ?? '')) return '盘口未知，无法判断价位'
  const side = order.direction === 'BUY' ? '买' : '卖', opposite = side === '买' ? '卖' : '买'
  const levels = recordedDepth(quote), exact = levels.find(level => level.price === order.price && level.side === side)
  if (exact) return exact.rank == null ? `已录${side}价位，挂量为零` : `已录${side}${exact.rank}${exact.quantity == null ? ' · 挂量未知' : ''}`
  const other = levels.find(level => level.price === order.price && level.side === opposite && level.rank != null)
  if (other) return `对手${opposite}${other.rank}价位`
  const bestBid = levels.find(level => level.side === '买' && level.rank === 1), bestAsk = levels.find(level => level.side === '卖' && level.rank === 1)
  if (bestBid && bestAsk && order.price > bestBid.price && order.price < bestAsk.price) return '买一与卖一之间'
  return recordedPriceRange(order.price, levels, side)
}

export function replayOrderPositionContext(order: ReplayOrder, projection: ReplayProjection, gaps: ReplayGap[]): { label: string; time: number | null } {
  const historical = !replayOnBookOrder(order)
  const row = historical ? projection.orderHistory.findLast(value => value.key === order.key && replayOnBookOrder(value)) : order
  if (!row) return { label: '挂单时盘口未记录', time: null }
  const time = historical ? row.time_us : projection.time_us
  const quote = historical ? projection.quoteHistory.findLast(value => value.symbol === order.symbol && value.time_us <= time && value.capture_seq <= row.capture_seq) : projection.quotes[order.symbol]
  return { label: `${historical ? '挂单时' : '当前'}：${replayOrderBookPosition(row, currentReplayQuote(quote, time, gaps))}`, time }
}

export function replayTradeLiquidity(trade: Pick<ReplayTrade, 'attributes' | 'conflict'>): string {
  const quality = trade.attributes.field_quality
  const state = quality && typeof quality === 'object' ? (quality as Record<string, unknown>).is_maker : undefined
  if (trade.conflict || state === 'missing' || state === 'invalid') return '主被动未知'
  return trade.attributes.is_maker === true ? '被动成交' : trade.attributes.is_maker === false ? '主动成交' : '主被动未知'
}
