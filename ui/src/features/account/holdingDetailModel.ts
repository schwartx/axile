import { isLivePosition } from '@/lib/derive'
import type { Position as RecordedPosition } from '@/types/api'
import type { Position } from '@/lib/api/runtime/account_pb'
import { currentHoldingPreview, type CurrentHoldingPreview } from '@/features/account/holdingPreview'
import type { CancelReceipt, CurrentOrder, CurrentOrdersSnapshot } from '@/lib/api/orders'
import type { AccountRebalancePlanRow, TargetSizingRow, TargetWeightSnapshot } from '@/types/api'

const EPS = 1e-9
const CN_EXCHANGES = new Set(['SHFE', 'DCE', 'CZCE', 'CFFEX', 'INE', 'GFEX'])

/** 只接受已知国内交易所的限定别名；两个不同交易所绝不合并。 */
export function sameHoldingSymbol(left: string, right: string): boolean {
  if (left === right) return true
  const qualified = (symbol: string) => {
    const [exchange, ...rest] = symbol.split('.')
    return CN_EXCHANGES.has(exchange) && rest.length === 1 ? rest[0] : null
  }
  return (!left.includes('.') && qualified(right) === left)
    || (!right.includes('.') && qualified(left) === right)
}

function symbolEntry<T>(values: Record<string, T> | null | undefined, symbol: string): T | undefined {
  if (!values) return undefined
  if (Object.hasOwn(values, symbol)) return values[symbol]
  const matches = Object.keys(values).filter(key => sameHoldingSymbol(key, symbol))
  return matches.length === 1 ? values[matches[0]] : undefined
}

function finite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function nonnegative(value: unknown): number | null {
  const number = finite(value)
  return number != null && number >= 0 ? number : null
}

export interface HoldingPreviewRow extends CurrentHoldingPreview {
  targetOnly?: boolean
  quantityTarget?: AccountRebalancePlanRow
  snapshotQuantity?: number | null
}

/** 已有持仓保留多空分行，追加尚未持有的非零目标，排序沿用持仓货值。 */
export function holdingPreviewRows(
  positions: Position[], equity: number, target: TargetWeightSnapshot | null, observed: boolean,
  quantityPlan?: AccountRebalancePlanRow[], projected = false,
): HoldingPreviewRow[] {
  const rows: HoldingPreviewRow[] = currentHoldingPreview(positions, equity)
  if (quantityPlan) {
    const bySymbol = Object.fromEntries(quantityPlan.map(row => [row.symbol, row] as const))
    const matched = new Set<AccountRebalancePlanRow>()
    for (const row of rows) {
      const quantityTarget = symbolEntry(bySymbol, row.symbol)
      if (!quantityTarget) continue
      row.quantityTarget = quantityTarget
      matched.add(quantityTarget)
    }
    for (const quantityTarget of quantityPlan) {
      if (matched.has(quantityTarget)) continue
      const { symbol, target_quantity: wanted } = quantityTarget
      const current = projected ? 0 : quantityTarget.current_quantity
      if (projected && wanted === 0) continue
      rows.push({ key: `${symbol}:target`, symbol, direction: (current || wanted || 0) < 0 ? 'short' : 'long',
        weight: null, volume: current == null ? null : Math.abs(current), availableVolume: current === 0 ? 0 : null,
        value: null, quantityTarget })
    }
    return rows
  }
  const quantityMode = target?.target_mode === 'quantity'
  const values = quantityMode ? target.raw_targets ?? {} : target?.account_weights ?? target?.weights ?? {}
  appendTargetOnlyRows(rows, values, observed, quantityMode ? 0 : EPS)
  if (quantityMode && target.sizing?.status === 'pending_execution') {
    for (const row of rows) {
      const goal = holdingTarget(target, row.symbol)
      if (goal.sizingAvailable) row.snapshotQuantity = goal.quantity
    }
  }
  return rows
}

function appendTargetOnlyRows(
  rows: HoldingPreviewRow[], targets: Record<string, number>, observed: boolean, minimum: number,
) {
  for (const [symbol, value] of Object.entries(targets)) {
    if (!Number.isFinite(value) || Math.abs(value) <= minimum || rows.some(row => sameHoldingSymbol(row.symbol, symbol))) continue
    rows.push({ key: `${symbol}:target`, symbol, direction: value < 0 ? 'short' : 'long',
      weight: observed ? 0 : null, volume: observed ? 0 : null, availableVolume: observed ? 0 : null,
      value: null, targetOnly: true })
  }
}

/** 调仓信号展示保存的数量快照，当前持仓与目标按各自的观测时间展示。 */
export function signalHoldingPreviewRows(
  positions: Position[] | undefined, equity: number, quantities: Record<string, number> | null,
): HoldingPreviewRow[] {
  const rows: HoldingPreviewRow[] = currentHoldingPreview(positions ?? [], equity)
  if (!quantities) return rows
  appendTargetOnlyRows(rows, quantities, positions !== undefined, 0)
  return rows.map(row => ({ ...row, snapshotQuantity: symbolEntry(quantities, row.symbol) ?? 0 }))
}

export interface SideHolding {
  volume: number | null
  available: number | null
  today: number | null
  yesterday: number | null
}

export interface HoldingBook {
  long: SideHolding
  short: SideHolding
}

type Holding = Position | RecordedPosition

function positionIsShort(position: Holding): boolean {
  return typeof position.direction === 'string' && /空|short/i.test(position.direction)
}

/** 今昨仓只读取统一模型保存的分项，不从可用量或净仓倒推。 */
export function holdingBook(positions: Holding[], symbol: string, observed: boolean): HoldingBook {
  const side = (short: boolean): SideHolding => {
    const rows = positions.filter(row => row.symbol && sameHoldingSymbol(row.symbol, symbol) && positionIsShort(row) === short)
    const sum = (read: (position: Holding) => unknown): number | null => {
      if (!observed) return null
      const values = rows.map(row => nonnegative(read(row)))
      return values.some(value => value == null) ? null : values.reduce<number>((total, value) => total + (value ?? 0), 0)
    }
    const extra = (row: Holding, key: string) =>
      !isLivePosition(row) && row.extra && typeof row.extra === 'object' ? (row.extra as Record<string, unknown>)[key] : undefined
    const today = (row: Holding) => isLivePosition(row) ? row.todayVolume : row.today_volume
    return { volume: sum(row => row.volume), available: sum(row => isLivePosition(row) ? row.availableVolume : row.available_volume),
      today: sum(row => today(row) ?? extra(row, short ? 'short_td' : 'long_td')),
      yesterday: sum(row => {
        const qty = today(row)
        return typeof qty === 'number' && row.volume != null ? row.volume - qty : extra(row, short ? 'short_yd' : 'long_yd')
      }) }
  }
  return { long: side(false), short: side(true) }
}

export interface HoldingTarget {
  weight: number | null
  quantity: number | null
  evidence: TargetSizingRow | null
  sizingAvailable: boolean
  forbidden?: boolean
}

// 同批禁投品种没有换算行。只在本次执行的单品种明细里使用完整的冻结行。
function currentSizing(target: TargetWeightSnapshot, symbol: string, row: TargetSizingRow | null): boolean {
  const sizing = target.sizing
  return sizing?.status === 'pending_execution' && target.source === 'execution'
    && !!target.execution_id && target.execution_id === sizing.execution_id
    && sizing.calculated_at === target.calculated_at && row?.status === 'SIZED'
    && sameHoldingSymbol(row.symbol, symbol) && row.sizing_mode === target.target_mode
    && finite(row.target_quantity) != null
}

/** 目标只认冻结的换算结果；对照接口按行情估算的数量不充当执行记录。 */
export function holdingTarget(target: TargetWeightSnapshot | null, symbol: string, forbidden = false): HoldingTarget {
  if (!target?.calculated_at || target.portfolio_closed_symbols?.some(closed => sameHoldingSymbol(closed, symbol))) {
    return { weight: null, quantity: null, evidence: null, sizingAvailable: false, forbidden }
  }
  const evidence = symbolEntry(target.sizing?.rows, symbol) ?? null
  const sizingAvailable = target.sizing?.status === 'available' || currentSizing(target, symbol, evidence)
  const direct = target.target_mode === 'quantity'
  const raw = finite(symbolEntry(direct ? target.raw_targets : target.account_weights ?? target.weights, symbol) ?? 0)
  const quantity = raw === 0 ? 0 : sizingAvailable
    ? finite(evidence?.target_quantity ?? symbolEntry(target.quantities, symbol)) : null
  return { weight: direct ? null : raw, quantity: forbidden ? null : quantity, evidence, sizingAvailable, forbidden }
}

export interface HoldingAction {
  kind: '买开' | '卖开' | '买平' | '卖平'
  quantity: number
}

export function holdingActions(book: HoldingBook, target: number | null, clearSides: boolean | null = false): HoldingAction[] | null {
  const long = book.long.volume, short = book.short.volume
  if (target == null || long == null || short == null || (target === 0 && clearSides === null)) return null
  const actions: HoldingAction[] = []
  if (clearSides && target === 0) {
    if (long > 0) actions.push({ kind: '卖平', quantity: long })
    if (short > 0) actions.push({ kind: '买平', quantity: short })
    return actions
  }
  // 普通目标按净仓差调整。先减反向持仓，只开超出可平数量的部分。
  const delta = target - (long - short)
  const buy = delta > 0
  const close = Math.min(Math.abs(delta), buy ? short : long)
  const open = Math.abs(delta) - close
  if (close > EPS) actions.push({ kind: buy ? '买平' : '卖平', quantity: close })
  if (open > EPS) actions.push({ kind: buy ? '买开' : '卖开', quantity: open })
  return actions
}

export interface HoldingProjection {
  book: HoldingBook | null
  actions: HoldingAction[] | null
  reason: string | null
  effect: 'aligned' | 'closer' | 'farther' | 'overshoot' | 'unchanged' | null
}

type ProjectionInput = {
  clearSides?: boolean | null
  book: HoldingBook
  target: number | null
  orders: CurrentOrdersSnapshot | null
  receipts: CancelReceipt[]
  observedAt: string | null
  stale: boolean
}

function observationIssue({ orders, receipts, observedAt, stale }: ProjectionInput): string | null {
  if (!orders || stale || !orders.complete) return '委托查询不完整或已过期'
  if (orders.data.some(order => order.uncertain || !['待成交', '已报', '部分成交'].includes(order.status))) return '部分委托或撤单结果尚未确认'
  if (receipts.some(receipt => ['submitting', 'unknown'].includes(receipt.state))) return '部分委托或撤单结果尚未确认'
  if (receipts.some(receipt => receipt.state === 'terminal' && orders.data.some(order =>
    order.orderId === receipt.orderId && order.symbol === receipt.symbol))) return '委托列表与撤单终态回执尚未同步'
  const observed = observedAt ? Date.parse(observedAt) : NaN
  const sampled = Date.parse(orders.sampledAt)
  if (!Number.isFinite(observed) || !Number.isFinite(sampled) || observed !== sampled) {
    return '持仓与委托采样时间不同，无法确认成交是否已计入持仓'
  }
  return null
}

function projectionEffect(book: HoldingBook, projected: HoldingBook, target: number | null, clearSides: boolean | null = false): HoldingProjection['effect'] {
  const before = holdingActions(book, target, clearSides)
  const after = holdingActions(projected, target, clearSides)
  if (!before || !after || target == null) return null
  if (!after.length) return 'aligned'
  const gap = (b: HoldingBook) => (b.long.volume ?? 0) - (b.short.volume ?? 0) - target
  if (!clearSides && Math.sign(gap(book)) * gap(projected) < -EPS) return 'overshoot'
  const distance = (items: HoldingAction[]) => items.reduce((sum, item) => sum + item.quantity, 0)
  const difference = distance(after) - distance(before)
  if (difference > EPS) return 'farther'
  return difference < -EPS ? 'closer' : 'unchanged'
}

function applyRemaining(book: HoldingBook, order: CurrentOrder): boolean {
  const remaining = nonnegative(order.remainingVolume)
  if (remaining == null) return false
  if (remaining <= EPS) return true
  const buy = ['BUY', '买入'].includes(order.direction)
  if (!buy && !['SELL', '卖出'].includes(order.direction)) return false
  const open = ['0', 'OPEN'].includes(order.offset ?? '')
  const close = ['1', '3', '4', 'CLOSE', 'CLOSETODAY', 'CLOSEYESTERDAY'].includes(order.offset ?? '')
  if (!open && !close) return false
  const side = open ? (buy ? book.long : book.short) : (buy ? book.short : book.long)
  if (side.volume == null) return false
  side.volume += open ? remaining : -remaining
  return true
}

/** 没有同一时刻的观测证据时，宁可待确认，也不把已成交部分再次加回。 */
export function projectHolding(input: ProjectionInput): HoldingProjection {
  const { book, target, orders, clearSides } = input
  const unknown = (reason: string): HoldingProjection => ({ book: null, actions: null, reason, effect: null })
  if (book.long.volume == null || book.short.volume == null) return unknown('持仓数量尚未确认')
  const issue = observationIssue(input)
  if (issue || !orders) return unknown(issue ?? '委托查询尚未完成')
  const projected: HoldingBook = { long: { ...book.long }, short: { ...book.short } }
  if (!orders.data.every(order => applyRemaining(projected, order))) return unknown('委托的买卖开平或剩余数量不完整')
  if ((projected.long.volume ?? 0) < -EPS || (projected.short.volume ?? 0) < -EPS) return unknown('在途平仓数量超过已观测持仓，需重新核对')
  const actions = holdingActions(projected, target, clearSides)
  return { book: projected, actions, reason: null, effect: projectionEffect(book, projected, target, clearSides) }
}
