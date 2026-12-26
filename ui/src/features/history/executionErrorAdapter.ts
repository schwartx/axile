import { historicalDiagnostic } from './historicalDiagnostic'
import { formatDuration } from '@/components/ui/duration'
import { PENDING_ORDER_CHECK } from '@/features/account/currentOrdersModel'
import { errorValueText, shortErrorReason, type ErrorEvidence, type ErrorInfo } from '@/lib/errorInfo'
import type { ExecuteRecord, ExecutionEvent, ExecutionArtifact, ExecutionStatus } from '@/types/api'

export interface EvidencePage<T> { data: T[]; count: number | null; complete: boolean; error: Error | null }

/** 独立读取每个来源的全部页；失败时保留此前已读内容与真实范围。 */
export async function readEvidencePages<T extends { id: number | null }>(
  fetchPage: (skip: number, limit: number) => Promise<{ data: T[]; count: number }>, signal: AbortSignal,
): Promise<EvidencePage<T>> {
  const data: T[] = []
  const ids = new Set<number>()
  let count = 0
  let captured = false
  try {
    for (;;) {
      signal.throwIfAborted()
      const page = await fetchPage(data.length, 500)
      signal.throwIfAborted()
      if (!Number.isInteger(page.count) || page.count < 0 || !Array.isArray(page.data)) throw new Error('证据分页响应无效')
      if (!captured) { count = page.count; captured = true }
      if (page.count < count) throw new Error('证据在读取期间减少，请重新读取')
      if (!page.data.length && data.length < count) throw new Error('证据分页不完整，请重新读取')
      for (const item of page.data.slice(0, count - data.length)) {
        if (item.id != null && ids.has(item.id)) throw new Error('证据分页重叠，请重新读取')
        if (item.id != null) ids.add(item.id)
        data.push(item)
      }
      if (data.length >= count) return { data, count, complete: true, error: null }
    }
  } catch (cause) {
    signal.throwIfAborted()
    return { data, count: captured ? count : null, complete: false, error: cause instanceof Error ? cause : new Error(String(cause)) }
  }
}

const isMapping = (value: unknown): value is Record<string, unknown> => value != null && typeof value === 'object' && !Array.isArray(value)
const dict = (value: unknown): Record<string, unknown> => isMapping(value) ? value : {}
const knownFields = ['error', 'technical_detail', 'traceback', 'formatted_traceback', 'outcome_reason', 'reason_code', 'error_id', 'diagnostics']
function errorFields(value: unknown, label: string, nested = false): ErrorEvidence[] {
  const source = dict(value)
  const fields = nested ? [...knownFields, 'message', 'details'] : knownFields
  const own: ErrorEvidence[] = fields.flatMap(key => {
    const value = source[key]
    if (value == null || value === '') return []
    return [{ label: `${label} · ${key}`, value: errorValueText(value), ...(typeof value === 'object' ? { structured: value } : key === 'technical_detail' && typeof value === 'string' ? historicalDiagnostic(value) : undefined) }]
  })
  if (!nested) {
    for (const key of ['error', 'technical_detail']) {
      if (typeof source[key] === 'object' && source[key] != null) own.push(...errorFields(source[key], `${label} · ${key}`, true))
    }
  }
  const worker = dict(dict(source.extra).worker_error)
  if (Object.keys(worker).length) { own.push({ label: `${label} · worker`, value: errorValueText(worker) }); own.push(...errorFields(worker, `${label} · worker`, true)) }
  const debugError = dict(source.debug).error
  if (debugError != null) { own.push({ label: `${label} · 已有错误`, value: errorValueText(debugError) }); if (typeof debugError === 'object') own.push(...errorFields(debugError, `${label} · 已有错误`, true)) }
  for (const [symbol, result] of Object.entries(dict(source.symbol_results))) {
    own.push(...errorFields(result, `${label} · ${symbol}`, true))
  }
  return own
}

export const catalogLabels: Record<string, string> = { instruments_waiting: '等待合约资料', instruments_ready: '合约资料就绪', instruments_failed: '合约资料失败' }
export function catalogEvidence(event: ExecutionEvent): ErrorEvidence | null {
  const label = catalogLabels[event.event_type]
  if (!label) return null
  const d = event.details
  const elapsed = d.elapsed_seconds
  const duration = typeof elapsed === 'number'
    ? elapsed > 0 && elapsed < 1 ? `${Math.round(elapsed * 1000)} 毫秒` : formatDuration(elapsed, elapsed % 1 === 0 ? 0 : 2)
    : null
  return { label: `${label} · 事件 ${event.id ?? event.seq}`, value: [
    d.message == null || d.message === label ? null : errorValueText(d.message),
    d.symbols == null ? null : `品种：${Array.isArray(d.symbols) ? d.symbols.join('、') : errorValueText(d.symbols)}`,
    duration == null ? null : `耗时：${duration}`,
  ].filter(item => item != null).join('\n') }
}

/** 请求终止不代表已终止。只给已确认的终态展示原文。 */
export function terminationReason(state?: string | null, reason?: string | null): string | null {
  return state === 'TERMINATED' && typeof reason === 'string' && reason.trim() ? reason : null
}

/** 优先使用记录中终止当时的核对结果。旧记录只有终止事件时保留事件证据。 */
export function terminationRisk(state: unknown, saved: unknown, events: ExecutionEvent[] = []): string | null {
  if (state != null && state !== 'TERMINATED') return null
  const facts = dict(saved)
  const stop = typeof facts.cancel_unconfirmed === 'boolean'
    ? facts : dict(events.find(event => event.event_type === 'execution_terminated')?.details?.termination)
  if (stop.cancel_unconfirmed !== true) return null
  const warning = stop.forced === true ? '执行进程已强制停止，挂单状态未确认' : '终止时挂单状态未确认'
  return `${warning}，原委托可能仍有效。${PENDING_ORDER_CHECK}`
}

/** 技术载荷只在专用适配器解析；既有原文逐字保留。 */
export function buildExecutionErrorInfo(input: {
  accountId: number; executionId?: string | null; recordId?: number | null; record?: ExecuteRecord | null
  status?: ExecutionStatus | null; events?: ExecutionEvent[]; artifacts?: ExecutionArtifact[]; scope?: ErrorEvidence[]
}): ErrorInfo {
  const evidence: ErrorEvidence[] = [{ label: '账户', value: String(input.accountId) }]
  if (input.executionId) evidence.push({ label: 'execution_id', value: input.executionId })
  const recordId = input.record?.id ?? input.recordId
  if (recordId != null) evidence.push({ label: '记录 ID', value: String(recordId) })
  if (input.status) evidence.push({ label: '最后已知状态', value: input.status.status })
  evidence.push(...(input.scope ?? []))
  const details: ErrorEvidence[] = []
  if (input.record) {
    const label = `记录 ${input.record.id}`
    details.push(...errorFields(input.record, `${label} · 主信息`))
    for (const [name, value] of [['输入', input.record.input], ['结果', input.record.result]] as const) {
      if (!isMapping(value)) details.push({ label: `${label} · ${name}根值（非对象）`, value: errorValueText(value) })
    }
    details.push(...errorFields(input.record.result, `${label} · 结果`))
  }
  if (input.status?.error) details.push({ label: '执行状态 · 原因', value: input.status.error })
  const stop = terminationReason(input.status?.status, input.status?.cancel_reason)
  const archived = terminationReason(input.record?.task_status, input.record?.termination_reason)
  if (stop) details.push({ label: '执行状态 · 终止原因', value: stop })
  if (archived && archived !== stop) details.push({ label: '执行记录 · 终止原因', value: archived })
  const record = input.record
  const saved = typeof record?.termination_cancel_unconfirmed === 'boolean'
    ? { cancel_unconfirmed: record.termination_cancel_unconfirmed, forced: record.termination_forced }
    : dict(record?.result).termination
  const risk = terminationRisk(input.status?.status ?? record?.task_status, saved, input.events)
  if (risk) details.push({ label: '终止时的委托状态', value: risk })
  for (const event of input.events ?? []) {
    const catalog = catalogEvidence(event)
    if (catalog) details.push(catalog)
    details.push(...errorFields(event.details, `事件 ${event.id ?? event.seq} · ${event.event_type}${event.symbol ? ` · ${event.symbol}` : ''}`))
  }
  for (const artifact of input.artifacts ?? []) details.push(...errorFields(artifact.content, `附件 ${artifact.id} · ${artifact.artifact_type}`))
  if (!details.length) details.push({ label: '已保存内容', value: '现有记录、事件和附件没有保存错误原文或 traceback。历史未保存的内容无法补回。' })
  const text = [...evidence.map(({ label, value }) => `${label}：${value}`), ...details.map(({ label, value }) => `${label}\n${value}`)].join('\n\n')
  return { evidence, details, text, message: shortErrorReason(details.find(({ label }) => !label.endsWith('根值（非对象）'))?.value ?? '未保存错误说明') }
}
