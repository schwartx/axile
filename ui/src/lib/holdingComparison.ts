import type { Position } from '@/lib/api/runtime/account_pb'
import type { AccountRebalancePlan, AccountRebalancePlanRow, TargetWeightSnapshot } from '@/types/api'

const EPS = 1e-9

export function displayTarget(target: TargetWeightSnapshot, positions?: Position[] | null) {
  const closed = new Set(target.portfolio_closed_symbols)
  if (!target.previous || !positions?.every(p => p.symbol && closed.has(p.symbol))) return target
  return { ...target.previous, closed_calculation: { calculated_at: target.calculated_at!, symbols: target.portfolio_closed_symbols! } }
}

function action(current: number, target: number): AccountRebalancePlanRow['action'] {
  if (Math.abs(current - target) <= EPS) return 'aligned'
  if (Math.abs(current) <= EPS) return 'open'
  if (Math.abs(target) <= EPS) return 'close'
  if (current * target < 0) return 'flip'
  return Math.abs(current) < Math.abs(target) ? 'increase' : 'reduce'
}

export function compareHoldings(target: TargetWeightSnapshot | null, positions: Position[] | null, equity: number | undefined,
  observedAt: string | null, signal = false): AccountRebalancePlan | null {
  if (!target?.calculated_at || !positions || !target.quantities) return null
  const quantity = target.target_mode === 'quantity'
  if (!quantity && !signal && !Number.isFinite(equity)) return null
  const current = new Map<string, { lots: number; value: number | null }>()
  for (const p of positions) {
    const symbol = p.symbol
    const net = p.netPosition
    const raw: unknown = net ?? p.volume
    const lots = typeof raw === 'string' && raw.trim() ? Number(raw) : raw
    if (!symbol || typeof lots !== 'number' || !Number.isFinite(lots)) return null
    const sign = /空|short/i.test(p.direction ?? '') ? -1 : 1
    const row = current.get(symbol) ?? { lots: 0, value: 0 }
    row.lots += net != null ? lots : sign * Math.abs(lots)
    if (p.marketValue == null && !quantity && !signal) return null
    row.value = p.marketValue == null || row.value == null ? null : row.value + sign * Math.abs(p.marketValue)
    current.set(symbol, row)
  }
  const { weights, quantities } = target
  if (Object.keys(weights).some(s => !Object.hasOwn(quantities, s))) return null
  const closed = new Set(target.portfolio_closed_symbols)
  const rows: AccountRebalancePlanRow[] = []
  for (const symbol of new Set([...current.keys(), ...Object.keys(quantities)])) {
    if (closed.has(symbol)) continue
    const { lots, value } = current.get(symbol) ?? { lots: 0, value: 0 }
    const goal = quantities[symbol] ?? 0
    const move = action(lots, goal)
    rows.push({
      symbol, current_quantity: lots, target_quantity: goal,
      current_weight: quantity || value == null ? null : equity && equity > 0 ? value / equity : 0,
      target_weight: quantity ? null : weights[symbol] ?? 0,
      action: move, aligned: move === 'aligned', side: move === 'aligned' ? 'none' : lots < goal ? 'buy' : 'sell',
      reference_quote_time: target.reference_quote_times?.[symbol],
    })
  }
  return {
    rows, off_symbol_count: rows.filter(r => !r.aligned).length, observed_at: observedAt,
    target_calculated_at: target.calculated_at, target_mode: target.target_mode,
    strategy_quantity: target.strategy_quantity, closed_calculation: target.closed_calculation,
  }
}
