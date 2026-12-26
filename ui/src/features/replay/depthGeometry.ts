import { currentReplayQuote, replayPriceBounds, replayOnBookOrder, replayPriceY, replayQuoteEnd, replayTimeX, type ReplayChartLayout, type ReplayPriceView } from '@/features/replay/chartGeometry'
import type { ReplayGap, ReplayLevel, ReplayOrder, ReplayProjection, ReplayQuote, ReplayRange, ReplayTrade } from '@/features/replay/types'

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

/** 买卖一价和有效期只随录制变化。保留空帧，避免跨停报断点连线。 */
export function replayBestHistory(quotes: ReplayQuote[], through: number, gaps: ReplayGap[]) {
  return quotes.map((quote, index) => {
    if (!currentReplayQuote(quote, quote.time_us, gaps)) return null
    return {
      start: quote.time_us,
      end: replayQuoteEnd(quote, quotes[index + 1]?.time_us ?? through, through, gaps),
      recording: quote.recording_id,
      bid: replayBestLevel(quote, '买')?.price,
      ask: replayBestLevel(quote, '卖')?.price,
    }
  })
}

/** 两个着色层共用可见的报价路径，每个观测保留独立起点和下一档的跳变。 */
export function replayBestPaths(history: ReturnType<typeof replayBestHistory>, range: ReplayRange, view: ReplayPriceView, layout: ReplayChartLayout) {
  // 过长的单条路径在密集盘口上栅格化较慢，分批提交且不截断相邻报价的跳变。
  const paths: Record<'bid' | 'ask', Path2D[]> = { bid: [], ask: [] }
  let visible = 0
  const sides = ['bid', 'ask'] as const
  for (let i = 0; i < history.length; i++) {
    const item = history[i]
    if (!item || item.end < range.start_us || item.start >= range.end_us) continue
    if (visible++ % 256 === 0) {
      paths.bid.push(new Path2D())
      paths.ask.push(new Path2D())
    }
    const x = replayTimeX(Math.max(range.start_us, item.start), range, layout)
    const right = replayTimeX(Math.min(range.end_us, item.end), range, layout)
    const next = history[i + 1]
    for (const side of sides) {
      const price = item[side]
      if (price == null) continue
      const path = paths[side].at(-1)!, y = replayPriceY(price, view, layout)
      path.moveTo(x, y)
      path.lineTo(Math.max(x + 1, right), y)
      if (next && next[side] != null && item.end === next.start && item.recording === next.recording) {
        path.lineTo(right, replayPriceY(next[side], view, layout))
      }
    }
  }
  return paths
}

function visitPrices(quotes: ReplayQuote[], orders: ReplayOrder[], trades: ReplayTrade[], visit: (price: number) => void) {
  for (const quote of quotes) {
    for (const level of quote.bids) visit(level.price)
    for (const level of quote.asks) visit(level.price)
  }
  for (const order of orders) if (order.price != null) visit(order.price)
  for (const trade of trades) if (trade.price != null) visit(trade.price)
}

export function replayObservedPriceView(quotes: ReplayQuote[], orders: ReplayOrder[], trades: ReplayTrade[], tick?: number | null): ReplayPriceView | null {
  const prices = new Set<number>()
  visitPrices(quotes, orders, trades, price => {
    if (Number.isFinite(price) && price > 0) prices.add(price)
  })
  return replayPriceBounds(prices, tick)
}

const roundedPrice = new Intl.NumberFormat('en-US', { useGrouping: false, maximumFractionDigits: 12 })

/** 旧录制按整段观察价格取最大小数位，科学计数及超过精度上限时沿用原有舍入。 */
export function replayObservedDecimals(quotes: ReplayQuote[], orders: ReplayOrder[], trades: ReplayTrade[]): number | undefined {
  let digits: number | undefined
  visitPrices(quotes, orders, trades, price => {
    if (digits === 12 || !Number.isFinite(price)) return
    const text = String(price)
    const dot = text.indexOf('.')
    let places = dot < 0 ? 0 : text.length - dot - 1
    if (places > 12 || text.includes('e')) {
      const rounded = roundedPrice.format(price)
      const point = rounded.indexOf('.')
      places = point < 0 ? 0 : rounded.length - point - 1
    }
    digits = Math.max(digits ?? 0, places)
  })
  return digits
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
