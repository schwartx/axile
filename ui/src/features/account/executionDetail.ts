import { shanghaiLabel } from '@/features/history/costs'
import { algorithmTimeLabel } from '@/features/account/algorithmSchedule'
import { catalogEvidence } from '@/features/history/executionErrorAdapter'
import { executionOutcome, executionTermination, isSessionClosedSkip, outcomeOf, type OutcomeView } from '@/features/account/executionOutcome'
import { isDegradedSnapshotSource } from '@/features/account/accountSnapshot'
import { isTerminalOrderStatus, recordOrders } from '@/features/account/recordOrders'
import type { CurrentOrder } from '@/lib/api/orders'
import { isActiveExecution } from '@/features/dashboard/execProgress'
import { positionAttributes } from '@/features/account/positionRecordsModel'
import { holdingBook } from '@/features/account/holdingDetailModel'
import { isQuantizedZero } from '@/features/account/sizingEvidenceModel'
/**
 * 把执行事件流 + 附件组合成「执行详情」视图模型（纯函数，与组件解耦、便于测试）。
 *
 * 详情页把这次执行的因果链路都用上：头条结论、目标变化（为什么调）、逐只子链
 * （意图→决策→下单→成交→到位）、外层生命周期脊柱、以及可下钻的原始证据。所有派生集中
 * 在此，组件只做渲染。
 */
import { eventError } from '@/features/account/executionRows'
import { executionReasonText, symbolSkipSummaryReason } from '@/features/account/executionReason'
import { describeFailureText, type FailureReason } from '@/features/account/failureReason'
import type {
  AccountSnapshotSource,
  ExecOrder,
  ExecutionArtifact,
  ExecutionEvent,
  ExecutionReconciliation,
  ExecutionStatus,
  SymbolReconciliation,
  SymbolTca,
  TargetSizingRow,
  Position,
} from '@/types/api'

/** 逐只动作分类（描述这次执行对该品种做了什么）。 */
export type ChainAction = 'reduce' | 'increase' | 'open' | 'close' | 'flip' | 'aligned' | 'skipped' | 'failed' | 'unknown'

/** 单只执行子链：意图→决策→下单→成交→到位，附带浮盈与断点。 */
export interface SymbolChain {
  symbol: string
  inProgress?: boolean
  status?: string | null
  action: ChainAction
  /** 执行前带号持仓。 */
  before: number | null
  /** 执行后带号持仓，待核对时不把查询值或缺失值当成确认空仓。 */
  after: number | null
  observedBefore: number | null
  observedAfter: number | null
  remaining?: { long: number; short: number }
  positionPending: boolean
  queriedAfter: number | null
  expectedAfter: number | null
  /** 意图带号目标量。 */
  target: number | null
  algorithm: string | null
  ordersCount: number | null
  side: 'buy' | 'sell' | 'none'
  /** 带号成交量（买正卖负）。 */
  filled: number
  buyFilled: number
  sellFilled: number
  /** 带号成交金额。 */
  filledValue: number | null
  valueCurrency?: string | null
  priceCurrency?: string | null
  avgPrice: number | null
  filledRatio: number | null
  /** 订单终态文案（已成交/已撤销/…）。 */
  terminalStatus: string | null
  clientOrderId: string | null
  /** 该只从触发到订单终态的耗时（秒）。 */
  legSeconds: number | null
  attainedRatio: number | null
  reached: boolean | null
  drift: number
  pnlBefore: number | null
  pnlAfter: number | null
  /** 逐只执行质量（TCA-lite）。 */
  tca: SymbolTca | null
  /** 订单→成交树。 */
  orders: ExecOrder[]
  /** 是否为断点（欠量/撤销/跳过/失败），供 UI 变红并默认展开。 */
  broken: boolean
  /** 断点原因（跳过/失败/撤销时的可读说明）。 */
  reason: string
  /** 当次 execution 持久化的目标数量换算依据。 */
  sizing: TargetSizingRow | null
}

/** 头条：整条链坍缩成的结论。 */
export interface ExecutionHeader {
  kind: string
  trigger: string
  durationSec: number | null
  reachedCount: number
  totalCount: number
  failedCount: number
  tradedReachedCount: number
  alreadyReachedCount: number
  quantizedZeroCount: number
  equityBefore: number | null
  equityAfter: number | null
  /** 敞口 = 持仓市值 / 总权益（%）。 */
  exposureBefore: number | null
  exposureAfter: number | null
  /**
   * 执行后账户快照来源；退化时逐品种仍可能保留算法先前确认的持仓。
   * 到位度以对账行的证据为准，不能由此来源标或执行状态直接推断。
   */
  sourcePosition: AccountSnapshotSource
  /**
   * 权益 / 敞口的来源标：跨端对比取两端较差者。
   * 只要有一端明确退化就不能比较，但不污染另一端已确认的持仓。
   */
  sourceEquity: AccountSnapshotSource
  success: boolean
}

/** 目标变化段：回答「为什么调仓」。 */
export interface TargetChange {
  quantityMode: boolean
  rows: { symbol: string; last: number | null; curr: number; strategy: number | null }[]
  algorithm: string | null
  priceStrategy: string | null
  algoParams: string | null
  algorithmSelection: string | null
  forbidden: string[]
  risk: string[]
}

/** 外层生命周期脊柱的一个节点。 */
export interface SpineNode {
  key: string
  label: string
  detail: string
  time: string
  status: 'INFO' | 'SUCCESS' | 'WARNING' | 'ERROR'
  broken: boolean
}

/** 账户前后书签：证据区用的结构化账户事实（替代裸 JSON）。 */
export interface AccountBookends {
  cashBefore: number | null
  cashAfter: number | null
  equityBefore: number | null
  equityAfter: number | null
  mvBefore: number | null
  mvAfter: number | null
  /** 使用执行初始报价回填的持仓参考市值。 */
  mvBeforeReference: boolean
  mvAfterReference: boolean
  /** 冻结输入里的执行超时（秒）。 */
  timeoutSec: number | null
}

/** 执行详情完整视图模型。 */
export interface ExecutionDetailModel {
  header: ExecutionHeader
  targetChange: TargetChange | null
  symbols: SymbolChain[]
  spine: SpineNode[]
  bookends: AccountBookends
  artifacts: ExecutionArtifact[]
  hasReconciliation: boolean
  /** 执行级失败判词（-1021 等翻成人话）；无 execution_failed 事件时为 null。 */
  failure: FailureReason | null
  conclusion: OutcomeView
  /** 执行任务状态真源；旧记录或接口不可用时为 null。 */
  task: ExecutionStatus | null
  terminationReason: string | null
  terminationDescription: string
  /** 终止后仍无法确认挂单状态时的风险提示。 */
  terminationWarning: string | null
}

/** 把执行结果压成一条自然语言结论；正常完成保持中性。 */
export function executionHeadline(
  model: ExecutionDetailModel,
): { level: 'neutral' | 'warn'; text: string } {
  if (model.task?.status === 'RUNNING') return { level: 'neutral', text: '执行中' }
  if (model.task?.status === 'TERMINATING') return { level: 'neutral', text: '正在终止' }
  const pending = model.symbols.some(symbol => symbol.positionPending)
  return {
    level: model.conclusion.warning || pending ? 'warn' : 'neutral',
    text: model.conclusion.text + (pending ? ' · 执行结束时持仓待核对' : ''),
  }
}

type Dict = Record<string, unknown>

const AT = {
  standardInput: 'standard_input',
  target: 'target_snapshot',
  before: 'account_snapshot_before',
  after: 'account_snapshot',
} as const

const SOURCE_RANK: Record<string, number> = { real: 0, assumed: 1, error: 2, unavailable: 3 }

/** 取某类型附件的 content（无则 null）。 */
function artifactContent(artifacts: ExecutionArtifact[], type: string): Dict | null {
  const found = artifacts.find((a) => a.artifact_type === type)
  return found ? (found.content as Dict) : null
}

function asDict(v: unknown): Dict | null {
  return v && typeof v === 'object' && !Array.isArray(v) ? (v as Dict) : null
}

function asNum(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) ? v : null
}

function asStr(v: unknown): string {
  return typeof v === 'string' ? v : ''
}

/** 秒级 ISO 本地时间戳 → `HH:MM:SS`。 */
function hhmmss(ts: string): string {
  return ts.includes('T') ? shanghaiLabel(ts).slice(11, 19) : ts.slice(0, 8)
}

/** 两个本地 ISO 时间戳的秒差（后-前），无法解析时为 null。 */
function diffSeconds(from: string | null, to: string | null): number | null {
  if (!from || !to) return null
  const a = Date.parse(from)
  const b = Date.parse(to)
  if (Number.isNaN(a) || Number.isNaN(b)) return null
  return (b - a) / 1000
}

/** 账户快照 content → account_assets 字典。 */
function accountAssets(content: Dict | null): Dict | null {
  return content ? asDict(content.account_assets) : null
}

/** 账户快照来源标；无则按传入回退。 */
function snapshotSource(content: Dict | null, assets: Dict | null): AccountSnapshotSource {
  const s = asStr(content?.source) || asStr(assets?.source)
  return (s || 'unavailable') as AccountSnapshotSource
}

/** 敞口 = 持仓市值 / 总权益（%）。 */
function exposure(assets: Dict | null): number | null {
  const mv = asNum(assets?.market_value)
  const eq = asNum(assets?.total_asset)
  if (mv == null || eq == null || eq === 0) return null
  return (mv / eq) * 100
}

/** 从账户快照读取每个标的的未实现盈亏。 */
function pnlBySymbol(assets: Dict | null): Map<string, number> {
  const out = new Map<string, number>()
  const positions = assets?.positions
  if (!Array.isArray(positions)) return out
  for (const p of positions) {
    const pd = asDict(p)
    const symbol = asStr(pd?.symbol)
    const pnl = pd && asNum(positionAttributes(pd).unrealized_pnl)
    if (symbol && pnl != null) out.set(symbol, pnl)
  }
  return out
}

/** 由前/后/目标（带号）派生逐只动作分类。 */
export function plannedPositionAction(before: number, target: number) {
  const eps = 1e-9
  if (Math.abs(before - target) < eps) return 'aligned'
  if (Math.abs(before) < eps && Math.abs(target) >= eps) return 'open'
  if (Math.abs(target) < eps) return 'close'
  if (Math.sign(before) !== Math.sign(target) && Math.abs(before) >= eps) return 'flip'
  return Math.abs(target) < Math.abs(before) ? 'reduce' : 'increase'
}

/** 订单方向枚举串（`OrderDirection.SELL`）→ 买/卖。 */
function orderSide(direction: string): 'buy' | 'sell' | 'none' {
  const d = direction.toUpperCase()
  if (d.includes('SELL') || direction.includes('卖')) return 'sell'
  if (d.includes('BUY') || direction.includes('买')) return 'buy'
  return 'none'
}

interface OrderInfo {
  terminalStatus: string | null
  filledRatio: number | null
  clientOrderId: string | null
  side: 'buy' | 'sell' | 'none'
  ts: string | null
}

function orderKey(symbol: unknown, orderId: unknown): string {
  return JSON.stringify([symbol, orderId])
}

function checkpointOrders(events: ExecutionEvent[]): Map<string, Dict> {
  const orders = new Map<string, Dict>()
  for (const event of events) {
    if (event.event_type !== 'position_checkpoint' || !event.symbol || !Array.isArray(event.details?.orders)) continue
    for (const value of event.details.orders) {
      const order = asDict(value)
      if (!order || !asStr(order.order_id)) continue
      orders.set(orderKey(event.symbol, order.order_id), { ...order, symbol: event.symbol })
    }
  }
  return orders
}

/** 同一委托的真实终态优先于超时当天记录的待确认状态。 */
function orderSettlementEvents(events: ExecutionEvent[]): Map<string, ExecutionEvent> {
  const byOrder = new Map<string, ExecutionEvent>()
  for (const event of events) {
    if (!event.symbol || !event.order_id) continue
    const key = orderKey(event.symbol, event.order_id)
    if (event.event_type === 'order_terminal' && event.status === 'SUCCESS' &&
        event.reason_family === 'EXCHANGE' && typeof asDict(asDict(event.details)?.order)?.terminal_status === 'string') {
      const previous = byOrder.get(key)
      const previousFill = asNum(asDict(previous?.details?.order)?.filled_volume) ?? 0
      const fill = asNum(asDict(event.details?.order)?.filled_volume) ?? 0
      if (previous?.event_type !== 'order_terminal' || fill >= previousFill) byOrder.set(key, event)
    } else if (event.event_type === 'order_terminal_pending' && !byOrder.has(key)) {
      byOrder.set(key, event)
    }
  }
  return byOrder
}

/** 逐只聚合 `order_terminal` 事件（取最后一条终态）。 */
function ordersBySymbol(events: ExecutionEvent[]): Map<string, OrderInfo> {
  const out = new Map<string, OrderInfo>()
  for (const e of events) {
    if (e.event_type !== 'order_terminal' || !e.symbol) continue
    const details = asDict(e.details)
    const order = asDict(details?.order)
    const exchange = asDict(details?.exchange)
    out.set(e.symbol, {
      terminalStatus: asStr(order?.terminal_status || order?.status) || null,
      filledRatio: asNum(order?.filled_ratio),
      clientOrderId: asStr(exchange?.client_order_id) || null,
      side: orderSide(asStr(order?.direction)),
      ts: e.ts_local_created || null,
    })
  }
  return out
}

interface DecisionInfo {
  algorithm: string | null
  ordersCount: number | null
  status: string | null
}

/** 逐只聚合 `symbol_decision_made` 事件。 */
function decisionsBySymbol(events: ExecutionEvent[]): Map<string, DecisionInfo> {
  const out = new Map<string, DecisionInfo>()
  for (const e of events) {
    if (e.event_type !== 'symbol_decision_made' || !e.symbol) continue
    const decision = asDict(asDict(e.details)?.decision)
    out.set(e.symbol, {
      algorithm: asStr(decision?.algorithm) || null,
      ordersCount: asNum(decision?.orders_count),
      status: asStr(decision?.status) || null,
    })
  }
  return out
}

/** 逐只聚合 `symbol_skipped` 事件的原因。 */
function skipsBySymbol(events: ExecutionEvent[]): Map<string, string> {
  const out = new Map<string, string>()
  for (const e of events) {
    if (e.event_type !== 'symbol_skipped' || !e.symbol) continue
    const reason = eventError(e) || symbolSkipSummaryReason(e.reason_code)
    if (reason) out.set(e.symbol, reason)
  }
  return out
}

/** 组装单只子链。 */
function buildSymbolChain(
  recon: Record<string, unknown>,
  startedAt: string | null,
  orders: Map<string, OrderInfo>,
  decisions: Map<string, DecisionInfo>,
  skips: Map<string, string>,
  pnlBefore: Map<string, number>,
  pnlAfter: Map<string, number>,
): SymbolChain {
  const symbol = asStr(recon.symbol)
  const before = asNum(recon.before)
  // 与存储层的对账口径一致。开仓被阻断时可能只有原因码，没有显式 false。
  const positionPending = recon.position_confirmed === false || recon.reason_code === 'COMMON.POSITION.UNCONFIRMED'
  const after = positionPending ? null : asNum(recon.after)
  const target = asNum(recon.target)
  // PARTIAL 也可能是持仓已到位但订单收尾失败；执行状态不能覆盖持仓对账事实。
  const reached = !positionPending && typeof recon.reached === 'boolean' ? recon.reached : null
  const order = orders.get(symbol)
  const decision = decisions.get(symbol)
  const skipReason = skips.get(symbol)
  const sizing = asDict(recon.sizing) as TargetSizingRow | null

  // 终止时可能只有委托或成交。缺失的仓位不能当作零，也不能用成交反推。
  const reference = target ?? after
  let action: ChainAction = before == null || reference == null ? 'unknown' : plannedPositionAction(before, reference)
  let reason = ''
  if (skipReason) {
    reason = skipReason
    if (reached !== true) action = 'skipped'
  }
  const outcome = outcomeOf(recon.status)
  if (outcome === 'FAILED') action = 'failed'
  if (outcome === 'BLOCKED') action = 'skipped'
  reason = typeof recon.error === 'string' ? recon.error : reason
  const sessionSkip = isSessionClosedSkip(recon)
  if (sessionSkip) {
    action = 'skipped'
    reason = asStr(recon.outcome_reason) || skipReason || '非交易时段，已正常跳过'
  }

  const long = asNum(recon.remaining_long), short = asNum(recon.remaining_short)
  const remaining = reached === false && long != null && short != null ? { long, short } : undefined
  if (remaining && /^(目标未完成，持仓|清仓未完成，剩余多仓)/.test(reason)) reason = ''
  const filled = asNum(recon.filled) ?? 0
  const orderRows = Array.isArray(recon.orders) ? (recon.orders as ExecOrder[]) : []
  const sideVolume = (side: 'buy' | 'sell') => orderRows.reduce((sum, row) =>
    sum + (row.side === side ? Math.abs(row.filled_volume ?? 0) : 0), 0)
  const buyFilled = sideVolume('buy'), sellFilled = sideVolume('sell')
  const terminalStatus = order?.terminalStatus ?? null
  const canceled = terminalStatus === '已撤销' || terminalStatus === '已拒绝'
  if (canceled && !reason) reason = terminalStatus ?? ''

  // 断点＝主动跳过、订单腿失败、或仓位掉出目标；「受阻/空跑但已到位」不再算断点（安静即好）。
  const broken = !sessionSkip && (action === 'skipped' || action === 'failed' || reached === false)

  return {
    symbol,
    inProgress: recon.inProgress === true,
    status: asStr(recon.status) || null,
    action,
    before,
    after,
    observedBefore: before,
    observedAfter: after,
    remaining,
    positionPending,
    queriedAfter: asNum(recon.position_observed),
    expectedAfter: asNum(recon.expected_volume),
    target,
    algorithm: decision?.algorithm ?? null,
    ordersCount: decision?.ordersCount ?? null,
    side: order?.side ?? (filled > 0 ? 'buy' : filled < 0 ? 'sell' : 'none'),
    filled, buyFilled, sellFilled,
    filledValue: asNum(recon.filled_value),
    valueCurrency: asStr(recon.value_currency) || null,
    priceCurrency: asStr(recon.native_currency) || null,
    avgPrice: asNum(recon.avg_price),
    filledRatio: order?.filledRatio ?? null,
    terminalStatus,
    clientOrderId: order?.clientOrderId ?? null,
    legSeconds: diffSeconds(startedAt, order?.ts ?? null),
    attainedRatio: positionPending ? null : asNum(recon.attained_ratio),
    reached,
    drift: positionPending ? 0 : asNum(recon.drift) ?? 0,
    pnlBefore: pnlBefore.get(symbol) ?? null,
    pnlAfter: pnlAfter.get(symbol) ?? null,
    tca: (asDict(recon.tca) as SymbolTca | null) ?? null,
    orders: orderRows,
    broken,
    reason,
    sizing,
  }
}

/** 人读的算法参数摘要（PASSIVE 挂单 · 追价…）。 */
function algoParamsText(params: Dict | null): string | null {
  if (!params) return null
  const parts: string[] = []
  const closeType = asStr(params.close_order_type)
  const openType = asStr(params.open_order_type)
  if (closeType === 'LIMIT' || closeType === 'MARKET') parts.push(`平仓${closeType === 'MARKET' ? '市价' : '限价'}`)
  if (openType === 'LIMIT' || openType === 'MARKET') parts.push(`开仓${openType === 'MARKET' ? '市价' : '限价'}`)
  if (params.chase_enabled === true) {
    const n = asNum(params.max_chase_count)
    const iv = asNum(params.chase_interval)
    parts.push(n != null && iv != null ? `追价≤${n}×${iv}s` : '追价')
  }
  return parts.length ? parts.join(' · ') : null
}

/** 组装目标变化段。 */
function buildTargetChange(artifacts: ExecutionArtifact[]): TargetChange | null {
  const target = artifactContent(artifacts, AT.target)
  const stdInput = asDict(artifactContent(artifacts, AT.standardInput)?.input)
  const curr = asDict(target?.account_target) ?? asDict(target?.curr_target) ?? asDict(stdInput?.curr_target)
  if (!curr) return null
  const strategy = asDict(target?.strategy_target)
  const last = asDict(target?.last_target) ?? asDict(stdInput?.last_target)
  const rows = Object.keys(curr).map((symbol) => ({
    symbol,
    curr: asNum(curr[symbol]) ?? 0,
    last: last ? asNum(last[symbol]) : null,
    strategy: strategy ? asNum(strategy[symbol]) : null,
  }))
  const algo = asDict(stdInput?.algorithm)
  const selection = asDict(stdInput?.algorithm_selection)
  const start = asStr(selection?.start), end = asStr(selection?.end)
  const forbidden = Array.isArray(stdInput?.forbidden_symbols) ? (stdInput.forbidden_symbols as string[]) : []
  const risk = Array.isArray(stdInput?.risk_symbols) ? (stdInput.risk_symbols as string[]) : []
  return {
    rows,
    quantityMode: (target?.target_mode ?? stdInput?.target_mode) === 'quantity',
    algorithm: asStr(algo?.method) || null,
    priceStrategy: asStr(asDict(algo?.params)?.price_strategy) || null,
    algoParams: algoParamsText(asDict(algo?.params)),
    algorithmSelection: selection
      ? (start && end ? `命中 ${algorithmTimeLabel(start, end)}（北京时间）` : '使用平时的算法')
      : null,
    forbidden,
    risk,
  }
}

/** 账户快照来源的降级人话（``real`` 为默认良好态、保持安静不显示）。 */
export const SOURCE_DEGRADED_LABEL: Record<string, string> = {
  assumed: '假设值',
  error: '读取失败',
  unavailable: '不可用',
}

/**
 * 「N 单 M 成交」文案。
 *
 * 成交笔数来自成交明细。明细为空但订单已有成交手数时不写「0 成交」，
 * 避免和订单行「成交 1/1 手 · 已成交」打架。
 */
export function formatOrderTradeCounts(
  nOrders: number,
  nTrades: number,
  hasFills: boolean,
  sep = ' ',
): string {
  const head = `${nOrders} 单`
  if (nTrades > 0) return `${head}${sep}${nTrades} 成交`
  if (hasFills) return head
  return `${head}${sep}0 成交`
}

/** 执行终态枚举 → 人话。 */
const STATUS_LABEL: Record<string, string> = {
  SUCCEEDED: '成功',
  FAILED: '失败',
  PARTIAL: '部分成功',
  BLOCKED: '受阻',
  NOOP: '空跑',
}

/**
 * 脊柱「算目标」的变更旗标：目标逐只独立，不塌成单一值，只报「变了没、往哪变」.
 *
 * 无上次目标 → 首次建目标；无一变化 → 目标未变；全下调/全上调/有增有减 → 下调/上调/调整。
 */
function targetSummary(tc: TargetChange | null): string {
  if (!tc || tc.rows.length === 0) return ''
  const hasLast = tc.rows.some((r) => r.last != null)
  if (!hasLast) return '首次建目标'
  const changed = tc.rows.filter((r) => r.last != null && r.last !== r.curr)
  if (changed.length === 0) return '目标未变'
  const allDown = changed.every((r) => r.curr < (r.last ?? r.curr))
  const allUp = changed.every((r) => r.curr > (r.last ?? r.curr))
  if (allDown) return '目标下调'
  if (allUp) return '目标上调'
  return '目标调整'
}

/** 逐只归入「减仓(阶段1)」或「开仓(阶段2)」，翻向两阶段都占。 */
function symbolPhase(s: SymbolChain): 'reduce' | 'increase' | 'both' | 'none' {
  if (s.action === 'skipped' && !s.broken) return 'none'
  switch (s.action) {
    case 'reduce':
    case 'close':
      return 'reduce'
    case 'increase':
    case 'open':
      return 'increase'
    case 'flip':
      return 'both'
    case 'aligned':
    case 'unknown':
      return 'none'
    default:
      if (s.before == null || s.target == null) return 'none'
      return Math.abs(s.target) < Math.abs(s.before) ? 'reduce' : 'increase'
  }
}

/** 构造一个阶段脊柱节点（并行调度、带到位与断点）。 */
function phaseNode(key: string, label: string, group: SymbolChain[], gateHint: string): SpineNode {
  const reached = group.filter((s) => s.reached === true).length
  const anyBroken = group.some((s) => s.broken)
  const pending = group.filter(s => s.positionPending).length
  const confirmed = group.length - pending
  const positions = pending
    ? `${confirmed ? `${reached}/${confirmed} 到位 · ` : ''}${pending} 只持仓待核对`
    : `${reached}/${group.length} 到位`
  const detail = `并行 ${group.length} 只 · ${positions}${gateHint}`
  return { key, label, detail, time: '', status: anyBroken ? 'WARNING' : 'SUCCESS', broken: anyBroken }
}

/** 由一条生命周期事件取时间与状态。 */
function eventAt(events: ExecutionEvent[], type: string): ExecutionEvent | undefined {
  return events.find((e) => e.event_type === type)
}

/** 组装外层生命周期脊柱。 */
function buildSpine(
  events: ExecutionEvent[],
  artifacts: ExecutionArtifact[],
  symbols: SymbolChain[],
  targetChange: TargetChange | null,
  failure: FailureReason | null,
  sessionClosed: boolean,
): SpineNode[] {
  const nodes: SpineNode[] = []
  const started = eventAt(events, 'execution_started')
  const input = eventAt(events, 'input_snapshotted')
  const target = eventAt(events, 'target_computed')
  const completed = eventAt(events, 'execution_completed')
  const failed = eventAt(events, 'execution_failed')

  const beforeContent = artifactContent(artifacts, AT.before)
  const beforeAssets = accountAssets(beforeContent)
  const afterContent = artifactContent(artifacts, AT.after)
  const afterAssets = accountAssets(afterContent)

  if (started) {
    nodes.push({
      key: 'started',
      label: '触发',
      detail: '',
      time: hhmmss(started.ts_local_created),
      status: 'INFO',
      broken: false,
    })
  }
  if (input) {
    const symbolCount = asNum(asDict(asDict(input.details)?.debug)?.symbol_count)
    nodes.push({
      key: 'input',
      label: '冻结输入',
      detail: symbolCount != null ? `${symbolCount} 品种` : '',
      time: hhmmss(input.ts_local_created),
      status: 'INFO',
      broken: false,
    })
  }
  if (beforeContent) {
    const src = snapshotSource(beforeContent, beforeAssets)
    nodes.push({
      key: 'before',
      label: '读执行前账户',
      detail: SOURCE_DEGRADED_LABEL[src] ?? '',
      time: hhmmss(asStr(beforeAssets?.update_time)),
      status: isDegradedSnapshotSource(src) ? 'WARNING' : 'INFO',
      broken: isDegradedSnapshotSource(src),
    })
  }
  for (const event of events) {
    const catalog = catalogEvidence(event)
    if (catalog) nodes.push({ key: `catalog:${event.id ?? event.seq}`, label: catalog.label.split(' · ')[0]!, detail: catalog.value,
      time: hhmmss(event.ts_local_created), status: event.status, broken: event.event_type === 'instruments_failed' })
  }
  if (target) {
    nodes.push({
      key: 'target',
      label: '算目标',
      detail: targetSummary(targetChange),
      time: hhmmss(target.ts_local_created),
      status: 'INFO',
      broken: false,
    })
  }
  const results = symbols.filter(symbol => symbol.status != null)
  if (results.length > 0) {
    const phase1 = results.filter((s) => {
      const p = symbolPhase(s)
      return p === 'reduce' || p === 'both'
    })
    const phase2 = results.filter((s) => {
      const p = symbolPhase(s)
      return p === 'increase' || p === 'both'
    })
    if (phase1.length > 0) nodes.push(phaseNode('phase1', '阶段1 减仓', phase1, ''))
    if (phase2.length > 0) {
      nodes.push(phaseNode('phase2', '阶段2 开仓', phase2, phase1.length > 0 ? ' · 阶段1 全成才跑' : ''))
    }
    // 全部到位无动作（aligned）时也给一个标记，别让脊柱在此断档。
    if (phase1.length === 0 && phase2.length === 0) {
      const skipped = results.filter(s => s.action === 'skipped' && !s.broken).length
      const unknown = results.filter(s => s.action === 'unknown').length
      const detail = unknown ? `${unknown} 只持仓变化未知` : skipped ? `${skipped} 只休市跳过` : `${results.length} 只无变动`
      nodes.push({ key: 'phase', label: '逐只执行', detail, time: '', status: 'INFO', broken: false })
    }
  }
  if (afterContent && !(sessionClosed && snapshotSource(afterContent, afterAssets) === 'unavailable')) {
    const src = snapshotSource(afterContent, afterAssets)
    nodes.push({
      key: 'after',
      label: '读执行后账户',
      detail: SOURCE_DEGRADED_LABEL[src] ?? '',
      time: hhmmss(asStr(afterAssets?.update_time)),
      status: isDegradedSnapshotSource(src) ? 'WARNING' : 'INFO',
      broken: isDegradedSnapshotSource(src),
    })
  }
  if (failed) {
    nodes.push({
      key: 'failed',
      label: '执行失败',
      detail: failure?.human || eventError(failed) || executionReasonText(failed.reason_code, '执行失败'),
      time: hhmmss(failed.ts_local_created),
      status: 'ERROR',
      broken: true,
    })
  } else if (completed) {
    const debug = asDict(asDict(completed.details)?.debug)
    const st = asStr(debug?.execution_status)
    nodes.push({
      key: 'completed',
      label: '对账',
      detail: STATUS_LABEL[st] ?? '完成',
      time: hhmmss(completed.ts_local_created),
      status: completed.status,
      broken: false,
    })
  }
  return nodes
}

/** 结果摘要尚未生成时，用已有目标、订单和事件建立逐只过程行。 */
function provisionalRows(
  events: ExecutionEvent[], artifacts: ExecutionArtifact[], liveOrders: CurrentOrder[],
  checkpoints: Map<string, Dict>, before: Dict | null, knownBefore: Set<string>,
): Map<string, Dict> {
  const input = asDict(artifactContent(artifacts, AT.standardInput)?.input)
  const target = artifactContent(artifacts, AT.target)
  const targets = asDict(target?.curr_target) ?? asDict(input?.curr_target) ?? {}
  const quantityMode = (target?.target_mode ?? input?.target_mode) === 'quantity'
  const rows = new Map<string, Dict>()
  const ensure = (symbol: string) => {
    let row = rows.get(symbol)
    if (!row) { row = { symbol, inProgress: true, reached: null }; rows.set(symbol, row) }
    return row
  }
  for (const symbol of Object.keys(targets)) {
    const row = ensure(symbol)
    if (quantityMode) row.target = asNum(targets[symbol])
  }
  const orders = new Map(checkpoints)
  for (const event of events) {
    if (!event.symbol) continue
    const row = ensure(event.symbol)
    const details = asDict(event.details)
    const decision = asDict(details?.decision)
    if (decision?.target_volume != null) row.target = asNum(decision.target_volume)
    if (details?.sizing) row.sizing = details.sizing
    if (decision?.status && ['symbol_decision_made', 'symbol_skipped'].includes(event.event_type)) {
      row.status = decision.status
      row.error = eventError(event)
      row.inProgress = false
    }
    const order = asDict(details?.order)
    if (event.order_id && order) {
      const key = orderKey(event.symbol, event.order_id)
      const previous = orders.get(key)
      if (event.event_type !== 'order_terminal' && isTerminalOrderStatus(previous?.status)) continue
      orders.set(key, { ...previous, ...order, symbol: event.symbol, order_id: event.order_id,
        status: order.terminal_status ?? order.status ?? previous?.status })
    }
  }
  for (const order of liveOrders) {
    ensure(order.symbol)
    const key = orderKey(order.symbol, order.orderId)
    const previous = orders.get(key)
    // 已保存的终态不被更早的运行中委托快照覆盖。
    if (!isTerminalOrderStatus(previous?.status)) orders.set(key, {
      symbol: order.symbol, order_id: order.orderId, direction: order.direction, order_type: order.orderType,
      price: order.price, avg_price: order.avgPrice, volume: order.volume, filled_volume: order.filledVolume, status: order.status,
    })
  }
  let positions: Position[] | undefined
  const grouped = new Map<string, Dict[]>()
  for (const order of orders.values()) {
    const symbol = asStr(order.symbol)
    const group = grouped.get(symbol) ?? []
    group.push(order)
    grouped.set(symbol, group)
  }
  for (const [symbol, row] of rows) {
    const own = grouped.get(symbol) ?? []
    if (!knownBefore.has(symbol) && Array.isArray(before?.positions)) {
      positions ??= before.positions.filter(position => asDict(position) != null) as Position[]
      const book = holdingBook(positions, symbol, true)
      row.before = book.long.volume == null || book.short.volume == null ? null : book.long.volume - book.short.volume
    }
    row.orders = recordOrders({ orders: own })
    row.filled = own.reduce((sum, order) => sum + ({ buy: 1, sell: -1, none: 0 }[orderSide(asStr(order.direction))]) * (asNum(order.filled_volume) ?? 0), 0)
  }
  return rows
}

/**
 * 由事件流与附件组合出执行详情视图模型.
 *
 * @param events - 执行事件流（`GET .../events`）。
 * @param artifacts - 执行附件（`GET .../artifacts`）。
 */
export function buildExecutionDetail(
  events: ExecutionEvent[],
  artifacts: ExecutionArtifact[],
  task: ExecutionStatus | null = null,
  summary: Record<string, unknown> | null = null,
  liveOrders: CurrentOrder[] = [],
): ExecutionDetailModel {
  const started = eventAt(events, 'execution_started')
  const startedAt = started?.ts_local_created ?? null
  const startedDebug = asDict(asDict(started?.details)?.debug)

  const recon = asDict(summary?.reconciliation) as unknown as ExecutionReconciliation | null
  const beforeAssets = accountAssets(artifactContent(artifacts, AT.before))
  const afterAssets = accountAssets(artifactContent(artifacts, AT.after))
  const srcBefore = recon?.account.source_before ?? snapshotSource(artifactContent(artifacts, AT.before), beforeAssets)
  const srcAfter = recon?.account.source_after ?? snapshotSource(artifactContent(artifacts, AT.after), afterAssets)

  const orders = ordersBySymbol(events)
  const decisions = decisionsBySymbol(events)
  const skips = skipsBySymbol(events)
  const pnlBefore = pnlBySymbol(beforeAssets)
  const pnlAfter = pnlBySymbol(afterAssets)

  const recordedSymbols = asDict(summary?.symbol_results)
  const evidenceBySymbol = new Map<string, SymbolReconciliation>()
  if (recordedSymbols) {
    for (const row of recon?.symbols ?? []) {
      if (!evidenceBySymbol.has(row.symbol)) evidenceBySymbol.set(row.symbol, row)
    }
  }
  const recordedRows = recordedSymbols ? Object.entries(recordedSymbols).map(([symbol, value]) => {
    const result = asDict(value) ?? {}
    const evidence = evidenceBySymbol.get(symbol)
    const row = { ...evidence, ...result, symbol, target: result.target_volume ?? evidence?.target,
      orders: recordOrders({ ...result, symbol }, evidence?.orders) }
    // 核对行已从冻结输入补齐权重和乘数。旧记录缺少核对依据时仍取原始结果。
    if (evidence?.sizing) row.sizing = evidence.sizing
    return row
  }) : recon?.symbols ?? []
  const checkpoints = checkpointOrders(events)
  // 只看本次会合并的记录。已确认的 0 与明确缺失的 null 都不能被临时估算覆盖。
  const knownBefore = new Set(recordedRows.filter(row => 'before' in row).map(row => row.symbol))
  const degraded = isDegradedSnapshotSource(srcBefore)
  const bySymbol = provisionalRows(events, artifacts, liveOrders, checkpoints, degraded ? null : beforeAssets, knownBefore)
  for (const row of recordedRows) {
    const provisional = bySymbol.get(row.symbol)
    const recorded = row.orders ?? []
    const recordedIds = new Set(recorded.map(order => order.order_id))
    const recovered = (provisional?.orders as ExecOrder[] | undefined)?.filter(order =>
      checkpoints.has(orderKey(row.symbol, order.order_id)) && !recordedIds.has(order.order_id)) ?? []
    bySymbol.set(row.symbol, { ...provisional, ...row, orders: recorded, recoveredOrders: recovered, inProgress: false })
  }
  const settlements = orderSettlementEvents(events)
  const symbols: SymbolChain[] = [...bySymbol.values()].map((s) => {
    const row = { ...s, inProgress: s.inProgress === true && isActiveExecution(task?.status) } as Record<string, unknown>
    if (degraded) row.before = null
    // 减仓未完成时，后续开仓可能只有未核清原因码。查询值不能作为确认仓位。
    if (row.position_confirmed === false || row.reason_code === 'COMMON.POSITION.UNCONFIRMED') {
      row.position_confirmed = false
      row.after = null
      row.reached = null
      row.attained_ratio = null
      if (isDegradedSnapshotSource(srcAfter)) row.position_observed = null
    } else if (isDegradedSnapshotSource(srcAfter)) {
      const final = asNum(row.final_volume)
      // 旧摘要可能把不可用快照当成空仓；不能沿用该占位值算出的到位度。
      if (final == null || final !== asNum(row.after)) {
        row.reached = null
        row.attained_ratio = null
      }
      row.after = final
    }
    const recovered = (row.recoveredOrders as ExecOrder[] | undefined) ?? []
    let quantityChanged = recovered.some(order => Boolean(order.filled_volume))
    const previousOrders = Array.isArray(row.orders) ? row.orders as ExecOrder[] : []
    const reconciled = [...previousOrders, ...recovered].map(order => {
      const key = orderKey(row.symbol, order.order_id)
      const settlement = settlements.get(key)
      const checkpoint = checkpoints.get(key)
      const recordedFill = order.filled_volume ?? 0
      const checkpointFill = asNum(checkpoint?.filled_volume) ?? 0
      let evidence = asDict(settlement?.details?.order)
      if (settlement?.event_type !== 'order_terminal') {
        if (checkpoint && isTerminalOrderStatus(checkpoint.status)) evidence = checkpoint
        if (isTerminalOrderStatus(order.status) && (evidence !== checkpoint || checkpointFill <= recordedFill)) return order
      }
      if (!evidence) return order
      const reported = asNum(evidence.filled_volume)
      if (recordedFill > (reported ?? 0) && recordedFill >= checkpointFill
        && (isTerminalOrderStatus(order.status) || order.snapshot_filled_volume != null)) return order
      const filled = reported == null ? order.filled_volume : Math.max(reported, recordedFill, checkpointFill)
      if (filled !== order.filled_volume) quantityChanged = true
      const average = reported === filled ? asNum(evidence.avg_price) : null
      return { ...order, status: asStr(evidence.terminal_status ?? evidence.status) || order.status,
        filled_volume: filled, avg_price: average ?? (filled === order.filled_volume ? order.avg_price : null) }
    })
    row.orders = reconciled
    if (quantityChanged) {
      row.filled = reconciled.reduce((sum, order) => sum + ({ buy: 1, sell: -1, none: 0 }[order.side]) * (order.filled_volume ?? 0), 0)
      row.avg_price = null
      row.filled_value = null
      if (row.tca) row.tca = { ...asDict(row.tca), slippage_bps: null }
    }
    return buildSymbolChain(row, startedAt, orders, decisions, skips, pnlBefore, pnlAfter)
  })

  // 取整到零也可能实际平仓。已成交的品种只计入成交到位。
  let tradedReachedCount = 0
  let quantizedZeroCount = 0
  let alreadyReachedCount = 0
  for (const s of symbols) {
    if (s.reached !== true) continue
    if (s.buyFilled || s.sellFilled || s.filled || s.orders.some(o => o.trades?.length)) tradedReachedCount++
    else if (isQuantizedZero(s.sizing)) quantizedZeroCount++
    else alreadyReachedCount++
  }
  const reachedCount = tradedReachedCount + quantizedZeroCount + alreadyReachedCount
  // 「项失败」是逐只成交结果口径：真正判失败的品种数，而非 ERROR 事件数。对账失败等
  // 生命周期 ERROR 只是逐只失败的回声，重复计入会虚增（交给脊柱表达即可）。
  const failedCount = symbols.filter((s) => s.action === 'failed').length

  // 账户来源与逐品种证据分别保留；权益/敞口比较取两端较差来源。
  const sourcePosition = srcAfter
  const sourceEquity = (SOURCE_RANK[srcBefore] ?? 0) >= (SOURCE_RANK[srcAfter] ?? 0) ? srcBefore : srcAfter

  const header: ExecutionHeader = {
    kind: asStr(startedDebug?.execution_kind) || task?.execution_kind || 'rebalance',
    trigger: asStr(startedDebug?.trigger_source) || '',
    durationSec: asNum(summary?.execution_time) ?? diffSeconds(task?.started_at ?? null, task?.finished_at ?? null),
    reachedCount,
    totalCount: symbols.length,
    failedCount,
    tradedReachedCount,
    alreadyReachedCount,
    quantizedZeroCount,
    equityBefore: isDegradedSnapshotSource(srcBefore) ? null : recon?.account.equity_before ?? asNum(beforeAssets?.total_asset),
    equityAfter: isDegradedSnapshotSource(srcAfter) ? null : recon?.account.equity_after ?? asNum(afterAssets?.total_asset),
    exposureBefore: isDegradedSnapshotSource(srcBefore) ? null : exposure(beforeAssets),
    exposureAfter: isDegradedSnapshotSource(srcAfter) ? null : exposure(afterAssets),
    sourcePosition,
    sourceEquity,
    success: summary?.success === true || (summary?.success == null && failedCount === 0 && symbols.length > 0),
  }

  const stdInput = asDict(artifactContent(artifacts, AT.standardInput)?.input)
  const isReferenceValue = (assets: Dict | null): boolean =>
    Array.isArray(assets?.positions) && assets.positions.some((position) =>
      asStr(asDict(position)?.valuation_source ?? asDict(asDict(asDict(position)?.extra)?.market_value_provenance)?.source)
        === 'ctp_first_tick_last_price_0014')
  const bookends: AccountBookends = {
    cashBefore: isDegradedSnapshotSource(srcBefore) ? null : asNum(beforeAssets?.available_cash),
    cashAfter: isDegradedSnapshotSource(srcAfter) ? null : asNum(afterAssets?.available_cash),
    equityBefore: header.equityBefore,
    equityAfter: header.equityAfter,
    mvBefore: isDegradedSnapshotSource(srcBefore) ? null : asNum(beforeAssets?.market_value),
    mvAfter: isDegradedSnapshotSource(srcAfter) ? null : asNum(afterAssets?.market_value),
    mvBeforeReference: isReferenceValue(beforeAssets),
    mvAfterReference: isReferenceValue(afterAssets),
    timeoutSec: asNum(stdInput?.execution_timeout),
  }

  const targetChange = buildTargetChange(artifacts)
  const termination = executionTermination(task, summary, events)
  // 摘要落库后仍可能发生生命周期错误或终止，任务的明确结论必须优先。
  const taskOverridesSummary = task?.status === 'FAILED' || task?.status === 'TERMINATED'
  const conclusionSource = taskOverridesSummary ? {
    ...summary,
    status: task?.output_status ?? (task?.status === 'FAILED' ? 'FAILED' : summary?.status),
    task_status: task?.status,
    error: task?.error ?? summary?.error,
  } : { ...summary, status: summary?.status ?? task?.output_status, task_status: termination ? 'TERMINATED' : task?.status, error: summary?.error ?? task?.error }
  const conclusion = executionOutcome(conclusionSource, task?.execution_kind === 'clear_positions')
  const failure = conclusion.sessionScope !== 'all' && ['FAILED', 'BLOCKED', 'PARTIAL'].includes(conclusion.state) && !!conclusion.reason
    ? describeFailureText(conclusion.reason || task?.error || '执行过程发生错误')
    : null

  return {
    header,
    targetChange,
    symbols,
    spine: buildSpine(events, artifacts, symbols, targetChange, failure, conclusion.sessionScope === 'all').map(node =>
      node.key === 'failed' || node.key === 'completed'
        ? { ...node, label: conclusion.text, detail: '', status: conclusion.warning ? 'WARNING' : 'INFO', broken: conclusion.warning }
        : node),
    bookends,
    artifacts,
    hasReconciliation: recon != null,
    failure,
    conclusion,
    task,
    terminationReason: termination?.reason ?? null,
    terminationDescription: termination?.description ?? '',
    terminationWarning: termination?.warning ?? null,
  }
}
