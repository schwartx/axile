import type { Position } from '@/types/api'

export interface EstimatedPosition extends Position {
  symbol: string
  direction: '多头' | '空头'
  volume: number
  market_value: number | null
  price: number | null
  quote_time: string | null
  closed: boolean
  pnl: number | null
  daily_holding_pnl?: number | null
  unrealized_pnl?: number | null
}

export interface Estimate {
  status: 'ok'
  price_basis?: 'mark' | 'last'
  base: number
  equity: number | null
  projected: boolean
  reconciling: boolean
  expired: boolean
  available: number
  observed_at: string
  positions: EstimatedPosition[]
}

export function holdingPnl(position: EstimatedPosition) {
  return position.unrealized_pnl ?? position.daily_holding_pnl
}

export function valuationNotice(estimate: Estimate): string | null {
  if (estimate.expired) return '交易日已切换 · 估值不完整'
  const { positions } = estimate
  const closed = positions.filter(position => position.closed).length
  const incomplete = estimate.equity == null || positions.some(p => holdingPnl(p) == null || p.market_value == null)
  const labels = []
  if (closed) labels.push(closed === positions.length ? '休市 · 快照估值' : '部分休市 · 快照估值')
  if (estimate.price_basis === 'last' && positions.some(p => !p.closed && !p.quote_time)) labels.push('等待行情 · 快照估值')
  if (incomplete) labels.push('估值不完整')
  if (estimate.reconciling) labels.push('持仓待对齐 · 沿用原基准估值')
  return labels.join(' · ') || null
}

export type Sample = Estimate | { status: 'refresh' | 'quotes' } | null
type Listener = (value: Sample) => void
const listeners = new Map<number, Set<Listener>>()
let publish: ((ids: number[]) => void) | undefined

function sync() {
  publish?.([...listeners.keys()])
}

export function bindEquityStream(send?: (ids: number[]) => void) {
  publish = send
  sync()
}

export function applyEquityFrame(frame: { data: Record<number, Sample> }) {
  for (const [id, group] of listeners) {
    group.forEach(receive => receive(frame.data[id] ?? null))
  }
}

export function subscribeEstimate(accountId: number, receive: Listener) {
  const group = listeners.get(accountId) ?? new Set<Listener>()
  group.add(receive)
  listeners.set(accountId, group)
  queueMicrotask(sync)
  return () => {
    group.delete(receive)
    if (!group.size) listeners.delete(accountId)
    queueMicrotask(sync)
  }
}
