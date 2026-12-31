import type { Operation } from '@/lib/api/operation'
import { RuntimeError, command } from '@/lib/api/runtime'
import { packObject, unpack, unpackObject } from './fields'
import type { GMSessions } from '@/features/setup/cron'
/** 账户相关接口。 */
import { apiGet, apiSend, apiTrial } from '@/lib/api/client'
import type { CostSummary, CostTrade } from '@/features/history/costs'
import type {
  Account,
  ResidentView,
  RebalancePreview,
  AccountNextRun,
  AccountControlPolicyEditorModel,
  AccountAssetSnapshotList,
  ExecuteRecord,
  ExecuteRecordList,
  ExecutionSymbolSummary,
  Message,
  PythonOutput,
  TargetWeightSnapshot,
} from '@/types/api'

/** 账户写入载荷；凭证只能从表单写入，绝不会存在于读取模型中。 */
export type AccountUpdatePayload = Partial<Omit<Account, 'backtest_weight_type'>> & {
  account_config?: Record<string, unknown>
  feishu_key?: string | null
  accept_positions?: ResidentView['held']
}

export async function getResidents(accountId: number, signal: AbortSignal, details = false) {
  const reply = await command(accountId, 'getResidents', { catalog: details, recent: details }, { signal })
  if (!reply.result) throw new Error('未收到常驻实例状态')
  return unpackObject(reply.result) as unknown as ResidentView
}

export interface AccountFeishuTestResult {
  ok: boolean
  message: string
  error_line?: number | null
  operation?: Operation
  output?: PythonOutput | null
}

/** 使用输入或已保存的 Webhook 推送样例执行结果通知卡片。 */
export function testAccountFeishu(
  id: number,
  feishuKey: string,
): Promise<AccountFeishuTestResult> {
  return apiTrial<AccountFeishuTestResult>(`/account/${id}/feishu/test`, {
    feishu_key: feishuKey,
  })
}

/** 用当前页面草稿运行一次样例执行通知函数。 */
export function testAccountNotificationFunction(id: number, code: string, feishuKey?: string | null, eventType: 'execution.finished' | 'supplement.cancelled' = 'execution.finished'): Promise<AccountFeishuTestResult> {
  return apiTrial<AccountFeishuTestResult>(`/account/${id}/notification/test`, {
    code,
    event_type: eventType,
    ...(feishuKey !== undefined ? { feishu_key: feishuKey } : {}),
  })
}

/** 读取与执行链路相同的默认飞书函数源码。 */
export async function getDefaultAccountNotification(id: number, signal?: AbortSignal): Promise<string> {
  const result = await apiGet<{ code: string }>(`/account/${id}/notification/default`, signal)
  return result.code
}

type ScheduleSkipReason = 'CALENDAR.CLOSED' | 'CALENDAR.NO_NIGHT_SESSION' | 'CALENDAR.SESSION_CLOSED' | 'CALENDAR.UNAVAILABLE' | 'BUSY'

export interface SchedulePreview {
  timezone: 'Asia/Shanghai'
  evaluated_at: string
  calendar: {
    requirement: 'required' | 'not_required'
    availability: 'available' | 'unavailable' | 'not_required'
    unavailable_reason: 'uncovered' | 'read_failed' | null
    calendar_id: string | null
    label: string | null
    coverage_start: string | null
    coverage_end: string | null
  }
  next_cursor: string | null
  has_more: boolean
  items: Array<{
    scheduled_at: string
    phase_label?: string | null
    base_scheduled_at?: string | null
    index?: number
    effective_count?: number
    is_last?: boolean
    calendar_day: string
    calendar_status: 'available_open' | 'available_closed' | 'unavailable' | 'not_required'
    action: 'execute' | 'skip'
    unavailable_reason: 'uncovered' | 'read_failed' | null
    calendar_id: string | null
    label: string | null
    reason_code: ScheduleSkipReason | null
  }>
}

export interface ScheduleSkipActivity {
  kind: 'schedule_skip'
  occurred_at: string
  id: number
  broker_type: string
  reason_code: ScheduleSkipReason
  calendar_day: string
  calendar_id: string
  calendar_label: string
}

export interface ActivityExecutionRecord {
  id: number | null
  execution_id: string | null
  created_at: string
  is_success: number
  status?: string | null
  task_status?: string | null
  error?: string | null
  outcome?: string | null
  outcome_reason?: string | null
  reason_code?: string | null
  execution_kind?: string | null
  symbol_results?: Record<string, ExecutionSymbolSummary>
  total_asset?: number | null
  /** 分析投影未知时为 null；已知无成交仍返回明确的空汇总。 */
  summary: CostSummary | null
  duration_sec: number | null
  trade_count: number | null
}

export interface ExecutionActivity {
  kind: 'execution'
  occurred_at: string
  record: ActivityExecutionRecord
}

export interface ActivitySymbolRow {
  symbol: string
  summary: CostSummary
  last_time: number
  n_trades: number
  trades?: CostTrade[]
}

export interface ActivitySymbolList {
  data: ActivitySymbolRow[]
  count: number
}

export type AccountActivity = ExecutionActivity | ScheduleSkipActivity

export interface AccountActivityList {
  data: AccountActivity[]
  count: number
}

/** 归档或恢复账户；恢复保持暂停。 */
export function setAccountArchived(id: number, archived: boolean): Promise<Account> {
  return apiSend<Account>('POST', `/account/${id}/${archived ? 'archive' : 'restore'}`)
}

/** 立即生成调仓信号，保存目标与资产快照并登记待发通知。 */
export function runAccountSignal(id: number): Promise<Message & { event_id: string }> {
  return apiSend('POST', `/account/${id}/signal/run`)
}

export function refreshSignalAssets(id: number): Promise<void> {
  return apiSend<void>('POST', `/account/${id}/signal/assets/refresh`)
}

/** 账户资产观测历史（最新在前）。 */
export function getAccountAssetSnapshots(
  id: number,
  params: { skip?: number; limit?: number } = {},
  signal?: AbortSignal,
): Promise<AccountAssetSnapshotList> {
  const q = new URLSearchParams()
  if (params.skip != null) q.set('skip', String(params.skip))
  if (params.limit != null) q.set('limit', String(params.limit))
  const qs = q.toString()
  return apiGet<AccountAssetSnapshotList>(`/account/${id}/asset_snapshots${qs ? `?${qs}` : ''}`, signal)
}

export function getAccountFeishuKey(id: number, signal: AbortSignal) {
  return apiGet<{ feishu_key: string | null }>(`/account/${id}/feishu/key`, signal)
}

/** 账户详情。 */
export function getAccount(id: number, signal?: AbortSignal): Promise<Account> {
  return apiGet<Account>(`/account/${id}`, signal)
}

/** 读取账户流控编辑模型；presetKey 用于无副作用预览另一预设方案。 */
export function getAccountControlPolicy(
  id: number,
  presetKey?: string,
  signal?: AbortSignal,
): Promise<AccountControlPolicyEditorModel> {
  const query = presetKey ? `?preset_key=${encodeURIComponent(presetKey)}` : ''
  return apiGet<AccountControlPolicyEditorModel>(`/account/${id}/control/policy${query}`, signal)
}

/** 账户下次调度执行时间。 */
export function getNextRun(id: number, signal?: AbortSignal): Promise<AccountNextRun> {
  return apiGet<AccountNextRun>(`/account/${id}/next_run_time`, signal)
}

/** 只读预览未来原始 Cron 触发点及其日历动作；after 严格续接其后的时间线。 */
export function previewSchedule(
  market: string,
  cronExpr: string,
  params: { after?: string | null; limit?: number; scheduled_ats?: string[]; gm_sessions?: GMSessions | null; supplement?: { count: number; interval_minutes: number } | null } = {},
  signal?: AbortSignal,
): Promise<SchedulePreview> {
  return apiSend<SchedulePreview>('POST', '/account/schedule-preview', {
    market,
    cron_expr: cronExpr,
    broker_options: params.gm_sessions ? { gm: params.gm_sessions } : {},
    supplement: params.supplement ?? null,
    ...(params.scheduled_ats ? { scheduled_ats: params.scheduled_ats } : {}),
    after: params.after ?? null,
    limit: params.limit ?? 5,
  }, signal)
}

function queryString(params: Record<string, string | number | undefined | null>): string {
  const query = new URLSearchParams()
  for (const [key, value] of Object.entries(params)) {
    if (value != null && value !== '') query.set(key, String(value))
  }
  const suffix = query.size ? `?${query}` : ''
  return suffix
}

/** 执行与休市跳过组成的账户活动流。 */
export function getAccountActivity(
  id: number,
  params: { skip?: number; limit?: number; since?: string; until?: string } = {},
  signal?: AbortSignal,
): Promise<AccountActivityList> {
  return apiGet<AccountActivityList>(`/account/${id}/activity${queryString(params)}`, signal)
}

/** 单次执行的原生成交，和按品种展开使用相同的成本字段。 */
export function getActivityTrades(id: number, executionId: string, signal: AbortSignal): Promise<CostTrade[]> {
  return apiGet(`/account/${id}/activity/executions/${encodeURIComponent(executionId)}/trades`, signal)
}

/** 实时按品种汇总。 */
export function getActivitySymbols(
  id: number,
  params: { since: string; until: string; symbol?: string },
  signal?: AbortSignal,
): Promise<ActivitySymbolList> {
  return apiGet<ActivitySymbolList>(`/account/${id}/activity/symbols${queryString(params)}`, signal)
}

/** 使用真实账户上下文主动重新计算并保存目标快照。 */
export function refreshAccountTargetSnapshot(id: number): Promise<TargetWeightSnapshot> {
  return apiSend<TargetWeightSnapshot>('POST', `/account/${id}/target_snapshot/refresh`)
}

/** 账户执行主记录（分页，默认最近 100 条）；不读取业务明细。 */
export function getExecuteRecords(
  id: number,
  params: { skip?: number; limit?: number; execution_id?: string; record_id?: number } = {},
  signal?: AbortSignal,
): Promise<ExecuteRecordList> {
  const q = new URLSearchParams()
  if (params.skip != null) q.set('skip', String(params.skip))
  if (params.limit != null) q.set('limit', String(params.limit))
  if (params.execution_id != null) q.set('execution_id', params.execution_id)
  if (params.record_id != null) q.set('record_id', String(params.record_id))
  const qs = q.toString()
  const promise = apiGet<ExecuteRecordList>(`/account/execute_records/${id}${qs ? `?${qs}` : ''}`, signal)
  return promise
}

/** 显式读取单条执行的输入与结果事实；详情不进入账户列表缓存。 */
export function getExecuteRecordDetail(
  accountId: number,
  recordId: number,
  signal?: AbortSignal,
): Promise<ExecuteRecord> {
  return apiGet<ExecuteRecord>(`/account/execute_records/${accountId}/${recordId}`, signal)
}

/** 创建账户。 */
export function createAccount(body: Record<string, unknown>): Promise<Account> {
  return apiSend<Account>('POST', '/account/', body)
}

export function restartAccount(id: number, instance: string) {
  return apiSend<void>('POST', '/account/' + id + '/restart?instance_id=' + encodeURIComponent(instance))
}

export function copyAccount(id: number, name: string): Promise<Account> {
  return apiSend<Account>('POST', `/account/${id}/copy`, { name })
}

export class UnconfirmedConfig extends Error {
  constructor() { super('保存结果未确认，请刷新账户核对') }
}

/** 更新账户（局部）。 */
export async function updateAccount(id: number, patch: AccountUpdatePayload) {
  const receipt = await command(id, 'updateConfig', { patch: packObject(patch) }).catch((cause: unknown) => {
    if (cause instanceof RuntimeError && cause.busy) throw new Error('账户正忙，请空闲后再保存')
    throw new UnconfirmedConfig()
  })
  const saved = command(id, 'waitConfig', receipt).catch(() => {
    throw new UnconfirmedConfig()
  }).then(reply => {
    const { outcome } = reply
    if (outcome.case === 'error') {
      const error = unpack(outcome.value) as string | { message: string }
      throw new Error(typeof error === 'string' ? error : error.message)
    }
    if (outcome.case !== 'account') throw new UnconfirmedConfig()
    return unpackObject(outcome.value) as unknown as Account
  })
  return { deferred: receipt.deferred, saved }
}

/** 删除账户。 */
export function deleteAccount(id: number): Promise<Message> {
  return apiSend<Message>('DELETE', `/account/${id}`)
}

/** 单次实时试算，不复用快照对比的轮询。 */
export function previewRebalance(id: number) {
  return apiSend<RebalancePreview>('POST', `/account/${id}/rebalance_preview`)
}

export type ChangeValue = { value: unknown } | { missing: true } | { hidden: true }
export type AccountChange = { field: string; context?: string; old: ChangeValue; new: ChangeValue }
type ChangeGroup = { change_id: number; created_at: string; items: AccountChange[] }

export function getAccountChanges(id: number, params: { field: string; skip: number; limit: number }, signal: AbortSignal) {
  return apiGet<{ data: ChangeGroup[]; count: number }>(`/account/${id}/changes${queryString(params)}`, signal)
}
