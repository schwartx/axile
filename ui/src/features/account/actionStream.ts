import { shanghaiLabel, shanghaiTime } from '@/features/history/costs'
import { executionOutcome } from '@/features/account/executionOutcome'
/**
 * 把执行事件流铺成每品种的「动作流」——因果排序的动词时间线（纯函数，便于测试）。
 *
 * 详情页的「结论层」（头条 + 逐只到位 + TCA）回答「结果对不对」，是把过程坍缩成的状态；
 * 本模块回答「过程发生了什么」，把同一批事件保留成流的形态：决策 → 挂单 → 追价 → 成交。
 *
 * 一次执行是「1 条控制面 + N 条并行品种工作流」，不是一根时间轴。故按品种分道，每道内
 * 按**因果次序**排：决策固定置顶（`symbol_decision_made` 是执行末尾补发的，时间戳偏晚，
 * 按时间排会掉到成交后面），其余按 (ts, seq)。追价撤旧单的终态事件按 `prev_order_id`
 * 归并抑制，避免每次追价都甩一行「撤销」噪声。
 */
import { eventError } from '@/features/account/executionRows'
import { executionReasonText } from '@/features/account/executionReason'
import { displayCurrencyUnit } from '@/lib/format'
import type { ExecOrder, ExecutionEvent } from '@/types/api'

/** 动作流的一行：一条事件渲染成的动词句。 */
export interface ActionLine {
  key: string
  /** `HH:MM:SS`；无时间时为空串。 */
  time: string
  /** 关联品种；生命周期事件为 null（骨干行）。 */
  symbol: string | null
  /** 动词短语文案。 */
  text: string
  chip?: { prefix: string; label: string; suffix: string; direction: number }
  status: 'INFO' | 'SUCCESS' | 'WARNING' | 'ERROR'
  /** 断点（失败/跳过/撤销/拒单）：供 UI 变红。 */
  broken: boolean
  /** 正向确认里程碑（成交/对账成功）：供 UI 上 accent 蓝，与「琥珀断点/中性过程」分三态。 */
  good: boolean
}

/** 交易接口声明的动作流数量与价格展示单位。 */
export interface ActionDisplayUnits {
  quantityLabel?: string
  quantityMaxDecimals?: number
  priceLabel?: string
}

type Dict = Record<string, unknown>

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

/** 带号数量：保留精度、裁掉尾随零；空值为空串。 */
function fmtQty(v: number | null, units: ActionDisplayUnits): string {
  if (v == null) return ''
  const value = v.toLocaleString('zh-CN', { maximumFractionDigits: units.quantityMaxDecimals ?? 6 })
  return units.quantityLabel ? `${value} ${units.quantityLabel}` : value
}

/** 价格按通用精度格式化，并在交易接口声明时追加报价单位。 */
function fmtPrice(v: number | null, units: ActionDisplayUnits): string {
  if (v == null) return ''
  const value = v.toLocaleString('zh-CN', { maximumFractionDigits: 6 })
  return units.priceLabel ? `${value} ${displayCurrencyUnit(units.priceLabel)}` : value
}

/** 订单方向枚举串（`OrderDirection.SELL`）→ 买/卖/空。 */
function sideText(direction: string): string {
  const d = direction.toUpperCase()
  if (d.includes('SELL') || direction.includes('卖')) return '卖'
  if (d.includes('BUY') || direction.includes('买')) return '买'
  return ''
}

/** 终态串归类：成交 / 撤销 / 拒单 / 过期。只认统一中文终态，避免 FILLED/部分成交被 includes 误判成全部成交。 */
function terminalKind(status: string): 'filled' | 'canceled' | 'rejected' | 'expired' | 'other' {
  if (status === '已成交') return 'filled'
  if (status === '已撤销') return 'canceled'
  if (status === '已拒绝') return 'rejected'
  if (status === '已过期') return 'expired'
  return 'other'
}

/** 执行对账终态枚举 → 人话。 */
const COMPLETION_LABEL: Record<string, string> = {
  SUCCEEDED: '成功',
  FAILED: '失败',
  PARTIAL: '部分成功',
  BLOCKED: '受阻',
  NOOP: '空跑',
}

type ActionText = Pick<ActionLine, 'text' | 'chip'>

function taggedText(prefix: string, label: string, suffix: string, direction: number): ActionText {
  return { text: prefix + label + suffix, chip: { prefix, label, suffix, direction } }
}

function orderText(action: string, side: string, qty: string, suffix = ''): ActionText {
  if (!side) return { text: action + (qty ? ' ' + qty : '') + suffix }
  return taggedText(action + ' ', [side, qty].filter(Boolean).join(' '), suffix, side === '买' ? 1 : -1)
}

/** 单条 `symbol_decision_made` → 文案（目标仓 + 算法 + 单数，失败带原因）。 */
function decisionText(e: ExecutionEvent, units: ActionDisplayUnits): ActionText {
  const d = asDict(asDict(e.details)?.decision)
  const target = asNum(d?.target_volume)
  const algorithm = asStr(d?.algorithm)
  const orders = asNum(d?.orders_count)
  const detail = [algorithm, orders == null ? '' : `${orders} 单`, d?.status != null ? executionOutcome(d).text : eventError(e)]
    .filter(Boolean).join(' · ')
  const suffix = detail ? ' · ' + detail : ''
  if (target == null) return { text: '决策' + suffix }
  const side = target > 0 ? '多 ' : target < 0 ? '空 ' : ''
  return taggedText('决策 · 目标仓 ', side + fmtQty(Math.abs(target), units), suffix, target)
}

/** 单条 `order_submitted` → 文案（普通挂单 / 市价兜底）。 */
function submitText(e: ExecutionEvent, units: ActionDisplayUnits, orders: readonly ExecOrder[]): ActionText {
  const details = asDict(e.details)
  const fallback = asDict(details?.fallback)
  if (fallback) {
    const side = sideText(asStr(fallback.direction))
    const vol = fmtQty(asNum(fallback.remaining_volume), units)
    return orderText('市价兜底挂单', side, vol)
  }
  const order = asDict(details?.order)
  const side = sideText(asStr(order?.direction))
  const vol = fmtQty(asNum(order?.volume), units)
  const isMarket = asStr(order?.order_type).toUpperCase() === 'MARKET'
  const submittedPrice = asNum(order?.price)
  const recordedPrice = submittedPrice === 0 && e.order_id
    ? orders.find(item => item.order_id === e.order_id)?.price
    : submittedPrice
  const price = fmtPrice(recordedPrice || null, units)
  return orderText(isMarket ? '市价下单' : '挂单', side, vol, !isMarket && price ? ' @' + price : '')
}

/** 单条追价（`order_submitted` + `COMMON.ORDER_CHASE`）→ 文案。 */
function chaseText(e: ExecutionEvent, units: ActionDisplayUnits): string {
  const c = asDict(asDict(e.details)?.chase)
  const to = fmtPrice(asNum(c?.to_price), units)
  if (e.reason_code === 'COMMON.ORDER_DEADLINE_REPRICE') return `到期前改报对手价${to ? ` → @${to}` : ''}`
  const idx = asNum(c?.index)
  const max = asNum(c?.max)
  const seq = idx != null ? `（第 ${idx}${max != null ? `/${max}` : ''} 次）` : ''
  return `追价${to ? ` → @${to}` : ''}${seq}`
}

/** 判定一条 `order_submitted` 是否为追价（带 `details.chase` 或专属 reason_code）。 */
function isChase(e: ExecutionEvent): boolean {
  return asDict(e.details)?.chase != null || e.reason_code === 'COMMON.ORDER_CHASE'
}

/** 单条 `order_terminal` → 文案（成交/撤销/拒单/过期 + 成交量与均价）。 */
function terminalText(e: ExecutionEvent, units: ActionDisplayUnits): ActionText & { broken: boolean; good?: boolean } {
  const order = asDict(asDict(e.details)?.order)
  const side = sideText(asStr(order?.direction))
  const status = asStr(order?.terminal_status || order?.status)
  const kind = terminalKind(status)
  const filled = fmtQty(asNum(order?.filled_volume), units)
  const volume = fmtQty(asNum(order?.volume), units)
  const avg = fmtPrice(asNum(order?.avg_price), units)
  const qty = filled && volume ? `${filled}/${volume}` : filled || volume
  const priceTail = avg && avg !== '0' ? ` @${avg}` : ''
  switch (kind) {
    case 'filled':
      return { ...orderText('成交', side, qty, priceTail), broken: false, good: true }
    case 'canceled':
      return { text: `撤销${filled && filled !== '0' ? `（已成 ${filled}）` : ''}`, broken: true }
    case 'rejected':
      return { text: '拒单', broken: true }
    case 'expired':
      return { text: '过期', broken: true }
    default:
      return { text: status ? `终态 ${status}` : '终态', broken: e.status === 'ERROR' }
  }
}

/** 解释当次平仓计划，预设费用说明不冒充实际账户费率。 */
function closePolicyText(e: ExecutionEvent): string {
  const d = asDict(asDict(e.details)?.futures_close_decision)
  if (!d) return '平仓规则'
  if (d.source === 'exchange') return `平仓规则 · ${asStr(d.reason) || '按交易所规则执行'}`
  const priority = d.priority === 'today_first' ? '先今后昨' : '先昨后今'
  const sources: Record<string, string> = { fee: '低手续费优先', preset: '品种预设', override: '人工覆盖', default: '默认顺序' }
  const parts = [`平仓规则 · ${priority}`, sources[asStr(d.source)] || '按品种规则']
  const yesterday = asNum(d.yesterday_cost), today = asNum(d.today_cost)
  if (yesterday != null && today != null) parts.push(`预计平昨 ${yesterday.toFixed(2)}／平今 ${today.toFixed(2)} 元/手`)
  if (asStr(d.fallback_reason)) parts.push(asStr(d.fallback_reason))
  if (asStr(d.preset_version)) parts.push(`预设 ${asStr(d.preset_version)}`)
  const legs = Array.isArray(d.legs) ? d.legs.map((leg) => {
    const row = asDict(leg)
    const name = row?.offset_flag === 'close_today' ? '平今' : row?.offset_flag === 'close_yesterday' ? '平昨' : '平仓'
    return `${name} ${asNum(row?.volume) ?? '—'} 手`
  }) : []
  if (legs.length) parts.push(legs.join(' → '))
  return parts.join(' · ')
}

/** 一条事件 → 动作流文案与断点标记（symbol=null 为生命周期骨干行）。 */
function lineOf(e: ExecutionEvent, units: ActionDisplayUnits, orders: readonly ExecOrder[]): ActionText & { broken: boolean; good?: boolean } {
  const err = eventError(e)
  switch (e.event_type) {
    case 'execution_started':
      return { text: '触发', broken: false }
    case 'input_snapshotted': {
      const n = asNum(asDict(asDict(e.details)?.debug)?.symbol_count)
      return { text: n != null ? `冻结输入 · ${n} 品种` : '冻结输入', broken: false }
    }
    case 'target_computed':
      return { text: '算出目标', broken: false }
    case 'futures_close_planned':
      return { text: closePolicyText(e), broken: false }
    case 'symbol_decision_made':
      return { ...decisionText(e, units), broken: e.status === 'ERROR' }
    case 'symbol_skipped':
      return { text: `跳过 · ${err || executionReasonText(e.reason_code, '未执行')}`, broken: true }
    case 'order_submitted':
      return isChase(e) ? { text: chaseText(e, units), broken: false } : { ...submitText(e, units, orders), broken: false }
    case 'position_checkpoint': {
      const rows = asDict(e.details)?.orders
      const states = Array.isArray(rows) ? rows.map(record => {
        const order = asDict(record)
        const filled = fmtQty(asNum(order?.filled_volume), { quantityMaxDecimals: units.quantityMaxDecimals })
        const volume = fmtQty(asNum(order?.volume), units)
        return [asStr(order?.status), filled && volume ? `成交 ${filled}/${volume}` : ''].filter(Boolean).join(' · ')
      }).filter(Boolean) : []
      return { text: ['订单状态已记录', ...states].join(' · '), broken: e.status === 'ERROR' }
    }
    case 'order_terminal_pending':
      return { text: ['订单终态待确认', asStr(asDict(e.details)?.message)].filter(Boolean).join(' · '), broken: true }
    case 'order_position_reconciled':
      return { text: '已核对旧委托成交量', broken: false }
    case 'instruments_waiting':
      return { text: '等待合约资料', broken: false }
    case 'instruments_ready':
      return { text: '合约资料已就绪', broken: false }
    case 'instruments_failed':
      return { text: ['合约资料加载失败', err].filter(Boolean).join(' · '), broken: true }
    case 'order_acknowledged':
      return { text: '已受理', broken: false }
    case 'order_terminal':
      return terminalText(e, units)
    case 'execution_completed': {
      const st = asStr(asDict(asDict(e.details)?.debug)?.execution_status)
      return { text: `对账 · ${COMPLETION_LABEL[st] ?? '完成'}`, broken: false, good: st === 'SUCCEEDED' }
    }
    case 'execution_failed':
      return { text: err || executionReasonText(e.reason_code, '执行失败'), broken: true }
    case 'execution_terminated':
      return { text: '已终止', broken: true }
    case 'execution_termination_requested':
      return { text: '请求终止', broken: false }
    case 'execution_termination_acked':
      return { text: '确认终止', broken: false }
    default:
      return { text: err || executionReasonText(e.reason_code, e.event_type), broken: e.status === 'ERROR' }
  }
}

/** 事件因果 rank：决策/跳过为 0（置顶），订单级为 1（其内按时间排）。 */
function causalRank(e: ExecutionEvent): number {
  return e.event_type === 'symbol_decision_made' || e.event_type === 'symbol_skipped' ? 0 : 1
}

/**
 * 铺出单个品种的因果动作流.
 *
 * @param events - 整条执行的事件流（`GET .../events`）。
 * @param symbol - 目标品种。
 * @param units - 交易接口声明的数量与价格展示单位。
 * @param orders - 同一品种的订单记录，用于补足旧事件中的定价占位值。
 * @returns 该品种的动作行：决策置顶，其余按 (ts, seq)，追价撤旧单终态已抑制。
 */
export function buildSymbolActionStream(
  events: ExecutionEvent[],
  symbol: string,
  units: ActionDisplayUnits = {},
  orders: readonly ExecOrder[] = [],
): ActionLine[] {
  const scoped = events.filter((e) => e.symbol === symbol)

  // 追价重挂的旧单会各自收到一条「撤销」终态；按 prev_order_id 抑制，只留真实成交/失败。
  const superseded = new Set<string>()
  for (const e of scoped) {
    const prev = asDict(asDict(e.details)?.chase)?.prev_order_id
    if (typeof prev === 'string') superseded.add(prev)
  }
  const visible = scoped.filter(
    (e) => !(e.event_type === 'order_terminal' && e.order_id != null && superseded.has(e.order_id)),
  )

  const sorted = visible.sort((a, b) => {
    if (causalRank(a) !== causalRank(b)) return causalRank(a) - causalRank(b)
    const ta = Date.parse(a.ts_local_created)
    const tb = Date.parse(b.ts_local_created)
    if (!Number.isNaN(ta) && !Number.isNaN(tb) && ta !== tb) return ta - tb
    return a.seq - b.seq
  })

  return sorted.map((e, i) => {
    const { text, chip, broken, good } = lineOf(e, units, orders)
    return { key: `${e.seq}-${i}`, time: hhmmss(e.ts_local_created), symbol: null, text, chip, status: e.status, broken, good: good ?? false }
  })
}

/** 从订单事件和逐笔成交还原品种过程，检查点只补充首次出现的订单终态。 */
export function symbolTimeline(events: ExecutionEvent[], units: ActionDisplayUnits, orders: ExecOrder[]) {
  const steps: (ActionText & { stamp: number; time: string; actionName: string; dateConflict: boolean })[] = []
  const terminalStates = new Map<string, string>()
  const fillConfirmations = new Map<string, string>()
  const terminalDates = new Map<string, string>()
  const fills: { orderId: string; time: string; trade: ExecOrder['trades'][number]; side: string }[] = []
  const tradeOrders = new Set<string>()
  let firstSubmit: number | undefined
  let lastTrade: number | undefined
  let chases = 0
  function add(time: string, action: ActionText, actionName: string, dateConflict = false) {
    const stamp = shanghaiTime(time)
    if (Number.isFinite(stamp)) steps.push({ ...action, stamp, time: hhmmss(time), actionName, dateConflict })
  }
  for (const order of orders) {
    for (const trade of order.trades) {
      if (!trade.time || !Number.isFinite(shanghaiTime(trade.time))) continue
      fills.push({ orderId: order.order_id, time: trade.time, trade, side: sideText(order.side) })
      tradeOrders.add(order.order_id)
    }
  }
  const sorted = [...events].sort((a, b) => shanghaiTime(a.ts_local_created) - shanghaiTime(b.ts_local_created) || a.seq - b.seq)
  for (const e of sorted) {
    const time = e.ts_local_created
    if (e.event_type === 'order_submitted') {
      if (isChase(e)) {
        chases++
        add(time, { text: chaseText(e, units) }, '追价')
      } else {
        if (Number.isFinite(shanghaiTime(time))) firstSubmit ??= shanghaiTime(time)
        add(time, submitText(e, units, orders), '挂单')
      }
      continue
    }
    if (e.event_type !== 'position_checkpoint' && e.event_type !== 'order_terminal') {
      if (e.status === 'ERROR' || e.status === 'WARNING') {
        if (e.event_type !== 'symbol_decision_made') add(time, lineOf(e, units, orders), '上一动作')
      }
      continue
    }
    const records = e.event_type === 'order_terminal' ? [e.details?.order] : e.details?.orders
    if (!Array.isArray(records)) continue
    for (const record of records) {
      const o = asDict(record)
      const status = asStr(o?.terminal_status || o?.status)
      if (terminalKind(status) === 'other') continue
      const id = asStr(o?.order_id) || e.order_id
      if (id && status === '已成交' && !fillConfirmations.has(id) && Number.isFinite(shanghaiTime(time))) fillConfirmations.set(id, time)
      if (id && !terminalDates.has(id)) terminalDates.set(id, shanghaiLabel(time).slice(0, 10))
      if (id && (terminalStates.get(id) === status || (status === '已成交' && tradeOrders.has(id)))) continue
      if (id) terminalStates.set(id, status)
      const volume = asNum(o?.volume)
      const filled = asNum(o?.filled_volume)
      const tally = filled != null && volume != null ? ` · 成交 ${fmtQty(filled, { ...units, quantityLabel: '' })}/${fmtQty(volume, units)}` : ''
      const orderPrice = asNum(o?.price) ?? orders.find(order => order.order_id === id)?.price
      const label = status === '已撤销' && filled === 0 ? '未成交，撤单' : status
      add(time, { text: label + (orderPrice ? ' @' + fmtPrice(orderPrice, units) : '') + (label === status ? tally : '') }, status === '已撤销' ? '撤单' : status)
    }
  }
  for (const fill of fills) {
    const terminalDate = terminalDates.get(fill.orderId)
    const dateConflict = !!terminalDate && shanghaiLabel(fill.time).slice(0, 10) > terminalDate
    const confirmation = dateConflict ? fillConfirmations.get(fill.orderId) : undefined
    const time = confirmation ?? fill.time
    const label = confirmation ? '收到成交回报' : '成交'
    const price = fill.trade.price
    add(time, orderText(label, fill.side, fmtQty(fill.trade.volume, units), price == null ? '' : ' @' + fmtPrice(price, units)), label, dateConflict && !confirmation)
    lastTrade = Math.max(lastTrade ?? -Infinity, shanghaiTime(time))
  }
  steps.sort((a, b) => a.stamp - b.stamp)
  const duration = !steps.some(step => step.dateConflict) && firstSubmit != null && lastTrade != null && lastTrade >= firstSubmit ? (lastTrade - firstSubmit) / 1000 : null
  return { steps, duration, chases }
}
