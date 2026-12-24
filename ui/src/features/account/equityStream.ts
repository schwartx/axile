import { shanghaiTime } from '@/features/account/executionValues'
import type { AccountAssetSnapshot, Position } from '@/types/api'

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
  trading_day?: string
  static_balance?: number | null
  equity: number | null
  projected: boolean
  reconciling: boolean
  expired: boolean
  available: number
  observed_at: string
  positions: EstimatedPosition[]
}

/** 柜台核对后 projected 会恢复为 false，新的观测未必已经写入资产快照。 */
export function holdingObservation(frame: Estimate | null, snapshot?: AccountAssetSnapshot | null) {
  const assets = snapshot?.assets
  const saved = Array.isArray(assets?.positions) && !['assumed', 'error', 'unavailable'].includes(String(assets.source))
    ? assets.positions : null
  const savedAt = typeof assets?.update_time === 'string' ? assets.update_time : snapshot?.created_at
  // 掘金的估值与资产分别采时，只有 CTP 和币安共用同一个观测时间。
  const age = frame && saved && savedAt && frame.price_basis !== 'last'
    ? shanghaiTime(savedAt) - shanghaiTime(frame.observed_at) : 0
  const estimate = age > 0 ? null : frame
  // 同一次观测保留柜台原生字段，估值表仍用实时行情。
  const live = estimate && (estimate.projected || !saved || age < 0) ? estimate : null
  return { estimate, live, records: live?.positions ?? saved, observedAt: live?.observed_at ?? savedAt ?? null }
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
