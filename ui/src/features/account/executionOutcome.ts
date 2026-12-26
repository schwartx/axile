import { PENDING_ORDER_CHECK } from '@/features/account/currentOrdersModel'
import type { ExecutionEvent, ExecutionStatus } from '@/types/api'

/** 只读取执行记录已有字段，不从错误文本推断机器态。BLOCKED 标题认 reason_code，不解析 error。 */
const SESSION_CLOSED = 'COMMON.SESSION.CLOSED'
type Dict = Record<string, unknown>
const dict = (value: unknown): Dict => value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Dict : {}
const text = (value: unknown): string => typeof value === 'string' ? value : ''
const count = (value: unknown): number | null => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null
/** 业务详情与分析快照摘要使用各自接口；平铺活动摘要直接读取已有字段。 */
const resultOf = (record: Dict): Dict => 'result' in record ? dict(record.result) : 'raw_result' in record ? dict(record.raw_result) : record
/** 主记录的明确空值仍是事实，不能被结果内较早的状态或原因覆盖。 */
const fieldOf = (record: Dict, result: Dict, key: string): unknown => Object.hasOwn(record, key) ? record[key] : result[key]
const displayFieldOf = (record: Dict, result: Dict, key: string): unknown => record[`display_${key}`] ?? fieldOf(record, result, key)
const affectedStates = new Set(['BLOCKED', 'PARTIAL', 'FAILED'])
export type ViewState = 'SUCCEEDED' | 'NOOP' | 'BLOCKED' | 'PARTIAL' | 'FAILED' | 'TERMINATED' | 'UNKNOWN'
export interface OutcomeView {
  state: ViewState
  title: string
  tone: 'neutral' | 'warn'
  reason: string
  symbolCount: number | null
  affectedCount: number
  tradeCount: number | null
  symbols: string[]
  text: string
  warning: boolean
  sessionScope: 'all' | 'partial' | null
}

function recordedReason(raw: Dict, results: Dict[]): string {
  const termination = dict(raw.termination)
  const outcomes = Object.values(dict(termination.cancel_outcomes ?? dict(dict(termination.audit_evidence).unrecognized_fields).cancel_outcomes)).map(dict)
  const retained = outcomes.filter(item => item.terminal !== true)
  if (retained.length) {
    const restricted = retained.filter(item => item.request_status === 'restricted' && !item.query_error).length
    const failed = retained.filter(item => item.request_status === 'failed').length
    return [restricted ? `${restricted} 笔委托撤单受限，仍需跟踪` : '', failed ? `${failed} 笔撤单失败` : '',
      retained.length > restricted + failed ? `${retained.length - restricted - failed} 笔订单终态待确认` : ''].filter(Boolean).join('；')
  }
  const reason = text(raw.error)
  if (reason) return reason
  const affected = results.filter(result => affectedStates.has(text(result.status)))
  const reasons = affected.map(result => text(result.error))
  if (!reasons.some(Boolean)) return ''
  if (reasons.every(value => value === reasons[0])) return `${reasons[0]}${affected.length > 1 ? `，${affected.length} 个品种执行受阻` : ''}`
  return `${affected.length} 个品种执行受阻，原因不同`
}

export function isSessionClosedSkip(result: Dict): boolean {
  return result.status === 'NOOP' && result.reason_code === SESSION_CLOSED
    && !(Array.isArray(result.orders) && result.orders.length) && !(Array.isArray(result.trades) && result.trades.length)
}

function sessionScopeOf(state: ViewState, reasonCode: string, taskStatus: unknown, results: Dict[]): OutcomeView['sessionScope'] {
  if (['SUCCEEDED', 'NOOP'].includes(state)) {
    if (results.some(result => !['SUCCEEDED', 'NOOP'].includes(text(result.status)))) return null
    const skipped = results.filter(isSessionClosedSkip)
    if (skipped.length) return skipped.length === results.length ? 'all' : 'partial'
    return !results.length && state === 'NOOP' && reasonCode === SESSION_CLOSED ? 'all' : null
  }
  // 摘要不带委托明细，不能把已判失败的挂单归为休市跳过。
  if (taskStatus === 'FAILED' || !['BLOCKED', 'PARTIAL'].includes(state)) return null
  const closed = results.filter(result => result.status === 'BLOCKED')
  if (results.length && !closed.length) return null
  const sessionOnly = results.every(result => ['SUCCEEDED', 'NOOP'].includes(text(result.status)) || (
    result.status === 'BLOCKED' && (!result.reason_code || result.reason_code === SESSION_CLOSED)
    && !(Array.isArray(result.orders) && result.orders.length) && !(Array.isArray(result.trades) && result.trades.length)
  ))
  if (!sessionOnly) return null
  if (reasonCode !== SESSION_CLOSED) return taskStatus === 'SKIPPED' && state === 'BLOCKED' ? 'all' : null
  return state === 'PARTIAL' || results.length > closed.length ? 'partial' : 'all'
}

export function executionRecordView(value: unknown, clear = false): OutcomeView {
  const record = dict(value)
  const raw = resultOf(record)
  const entries = Object.entries(dict(raw.symbol_results)).map(([symbol, result]) => [symbol, dict(result)] as const)
  const results = entries.map(([, result]) => result)
  const symbols = entries.filter(([, result]) => affectedStates.has(text(result.status))).map(([symbol]) => symbol)
  const affectedCount = symbols.length || entries.length
  const taskStatus = fieldOf(record, raw, 'task_status')
  const status = text(displayFieldOf(record, raw, 'status'))
  const state: ViewState = taskStatus === 'TERMINATED' ? 'TERMINATED' : ['SUCCEEDED', 'NOOP', 'BLOCKED', 'PARTIAL', 'FAILED'].includes(status) ? status as ViewState : 'UNKNOWN'
  const isClear = clear || fieldOf(record, raw, 'execution_kind') === 'clear_positions'
  const reasonCode = text(fieldOf(record, raw, 'reason_code'))
  const sessionScope = sessionScopeOf(state, reasonCode, taskStatus, results)
  const blockedTitle = sessionScope === 'all'
    ? '休市跳过'
    : sessionScope === 'partial' ? '部分品种休市 · 执行未全部完成'
    : `未执行${affectedCount ? ` · ${affectedCount} 个品种执行受阻` : ''}`
  const title = {
    SUCCEEDED: isClear ? '清仓完成' : '调仓完成',
    NOOP: sessionScope === 'all' ? '非交易时段 · 本次已跳过' : isClear ? '无需清仓' : '无需调仓',
    BLOCKED: blockedTitle,
    PARTIAL: sessionScope === 'partial' ? '部分品种休市 · 执行未全部完成' : '执行未全部完成',
    FAILED: '执行失败', TERMINATED: '执行已终止', UNKNOWN: '执行状态未知',
  }[state]
  const warning = (affectedStates.has(state) && sessionScope !== 'all') || state === 'TERMINATED'
  const symbolCount = count(record.symbol_count) ?? (raw.symbol_results != null && typeof raw.symbol_results === 'object' && !Array.isArray(raw.symbol_results) ? entries.length : null)
  const observedTrades = results.filter(result => Array.isArray(result.trades))
  const tradeCount = count(record.trade_count) ?? (observedTrades.length ? observedTrades.reduce((total, result) => total + (result.trades as unknown[]).length, 0) : null)
  return { state, title, text: title, tone: warning ? 'warn' : 'neutral', warning,
    reason: recordedReason({ ...raw, error: displayFieldOf(record, raw, 'error') }, results) || (['SUCCEEDED', 'NOOP'].includes(state) ? text(raw.outcome_reason) || (sessionScope ? '非交易时段，已正常跳过' : '') : ''), symbols, symbolCount, affectedCount, sessionScope, tradeCount }
}

export const executionOutcome = executionRecordView

export function terminationDescription(trigger: unknown, mode: unknown) {
  const source = trigger === 'operator' ? '操作员请求' : trigger === 'external_order' ? '其他委托触发'
    : trigger === 'timeout' ? '执行超时' : trigger === 'disconnect' ? '连接中断' : trigger === 'send_unknown' ? '发送结果未知' : ''
  const action = mode === 'cancel_pending' ? '停止并请求撤单' : mode === 'graceful' ? '停止，保留挂单' : ''
  return [source, action].filter(Boolean).join(' · ')
}

export const orderReconciliationGuide = PENDING_ORDER_CHECK

export function terminationWarning(unconfirmed: unknown, forced?: unknown) {
  if (unconfirmed !== true) return null
  return (forced === true ? '执行进程已强制停止。' : '') + '终止时挂单状态未确认，原委托可能仍有效。' + orderReconciliationGuide
}

/** 终止请求不代表任务已停止。终态记录、完整结果和旧事件可能只保留其中一种。 */
export function executionTermination(task: ExecutionStatus | null | undefined, value: unknown, events: ExecutionEvent[] = []) {
  const record = dict(value), result = resultOf(record)
  const state = task?.status ?? fieldOf(record, result, 'task_status')
  const event = events.find(item => item.event_type === 'execution_terminated')
  if (state ? state !== 'TERMINATED' : !event) return null
  const saved = dict(result.termination), observed = dict(event?.details?.termination)
  const reason = [record.termination_reason, saved.reason, observed.reason, task?.cancel_reason]
    .map(text).find(reason => reason.trim()) ?? null
  // 终止时的确认结果由落库记录决定。旧事件只补全缺失字段。
  const warning = terminationWarning(
    record.termination_cancel_unconfirmed ?? saved.cancel_unconfirmed ?? observed.cancel_unconfirmed,
    record.termination_forced ?? saved.forced ?? observed.forced,
  )
  const description = terminationDescription(record.termination_trigger ?? saved.trigger ?? observed.trigger,
    record.termination_mode ?? saved.mode ?? observed.mode ?? task?.terminate_mode)
  return { reason, warning, description }
}

/** 摘要描述执行规模；结论单独由状态列显示。 */
export function executionRecordSummary(value: unknown, recordedTradeCount?: number | null): string {
  const record = dict(value)
  const raw = resultOf(record)
  const view = executionRecordView(value)
  const tradeCount = recordedTradeCount === undefined ? view.tradeCount : recordedTradeCount
  return [
    fieldOf(record, raw, 'execution_kind') === 'clear_positions' ? '清仓' : '调仓',
    view.symbolCount ? `${view.symbolCount} 个品种` : '',
    tradeCount == null ? '成交信息未获取' : tradeCount ? `${tradeCount} 笔成交` : '未记录成交',
  ].filter(Boolean).join(' · ')
}

export function outcomeOf(value: unknown): ViewState { return executionRecordView({ status: value }).state }
export function symbolPreview(symbols: string[]): string { return symbols.length ? `${symbols.length} 个品种执行未成功` : '' }
