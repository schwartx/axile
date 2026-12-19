import type { AccountRebalancePlan, AccountRebalancePlanRow, Position, TargetWeightSnapshot } from '@/types/api'

const EPS = 1e-9

export function displayTarget(target: TargetWeightSnapshot, positions?: Position[] | null) {
  const closed = new Set(target.portfolio_closed_symbols?.map(s => target.symbols?.[s] ?? s))
  if (!target.previous || !positions?.every(p => p.symbol && closed.has(p.canonical_symbol ?? p.symbol))) return target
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
    const symbol = p.canonical_symbol ?? p.symbol
    const net = p.net_position
    const raw: unknown = net ?? p.volume
    const lots = typeof raw === 'string' && raw.trim() ? Number(raw) : raw
    if (!symbol || typeof lots !== 'number' || !Number.isFinite(lots)) return null
    const sign = /空|short/i.test(p.direction ?? '') ? -1 : 1
    const row = current.get(symbol) ?? { lots: 0, value: 0 }
    row.lots += net != null ? lots : sign * Math.abs(lots)
    if (p.market_value == null && !quantity && !signal) return null
    row.value = p.market_value == null || row.value == null ? null : row.value + sign * Math.abs(p.market_value)
    current.set(symbol, row)
  }
  const canonical = (s: string) => target.symbols?.[s] ?? s
  const weights = new Map(Object.entries(target.weights).map(([s, w]) => [canonical(s), w]))
  const quantities = new Map(Object.entries(target.quantities).map(([s, q]) => [canonical(s), q]))
  if ([...weights.keys()].some(s => !quantities.has(s))) return null
  const closed = new Set(target.portfolio_closed_symbols?.map(canonical))
  const rows: AccountRebalancePlanRow[] = []
  for (const symbol of new Set([...current.keys(), ...quantities.keys()])) {
    if (closed.has(symbol)) continue
    const { lots, value } = current.get(symbol) ?? { lots: 0, value: 0 }
    const goal = quantities.get(symbol) ?? 0
    const move = action(lots, goal)
    rows.push({
      symbol, current_quantity: lots, target_quantity: goal,
      current_weight: quantity || value == null ? null : equity && equity > 0 ? value / equity : 0,
      target_weight: quantity ? null : weights.get(symbol) ?? 0,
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
