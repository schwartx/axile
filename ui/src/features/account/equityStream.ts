import type { EquityEstimate as Estimate, Position } from '@/lib/api/runtime/account_pb'

export type { Estimate, Position as EstimatedPosition }

export function holdingPnl(position: Position) {
  return position.unrealizedPnl ?? position.dailyHoldingPnl
}

export function holdingWeightPercent(position: Position | undefined, equity: Estimate['equity']) {
  if (position?.marketValue == null || equity == null || equity <= 0) return null
  const signed = position.direction === '多头' ? position.marketValue : -position.marketValue
  return 100 * signed / equity
}

export function valuationNotice(estimate: Estimate): string | null {
  if (estimate.expired) return '交易日已切换 · 估值不完整'
  const { positions } = estimate
  const closed = positions.filter(position => position.closed).length
  const incomplete = estimate.equity == null || positions.some(p => holdingPnl(p) == null || p.marketValue == null)
  const labels = []
  if (positions.some(p => p.valuationSource === 'ctp_day_close' || p.valuationSource === 'ctp_pre_settlement')) labels.push('休市品种按参考价计货值，盈亏沿用柜台')
  else if (closed) labels.push(closed === positions.length ? '休市 · 快照估值' : '部分休市 · 快照估值')
  if (estimate.priceBasis === 'last' && positions.some(p => !p.closed && !p.quoteTime)) labels.push('等待行情 · 快照估值')
  if (incomplete) labels.push('估值不完整')
  if (estimate.reconciling) labels.push('持仓待对齐 · 沿用原基准估值')
  return labels.join(' · ') || null
}
