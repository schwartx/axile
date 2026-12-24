import { apiGet, apiSend } from '@/lib/api/client'
import type { AccountPerformance, PerformanceSettings } from '@/types/api'
import type { CostSummary, CostTrade } from '@/features/history/costs'
import type { ChartSelection } from '@/features/history/chartModel'

export type PerformanceRange = '30' | '90' | 'all'
export interface CostExecutionRow {
  key: string
  record: { id: number; execution_id: string | null; created_at: string; is_success: number; raw_result: { status?: string; task_status?: string; error?: string; reason_code?: string; execution_kind?: string; symbol_results?: Record<string, unknown> } }
  noop: boolean
  durationSec?: number | null
  symbolCount: number
  symbols?: string[]
  tradeCount?: number | null
  positionCount?: number | null
  positions?: Array<{ symbol: string; quantity: number; direction: string }> | null
  transactions?: TransactionPreview[]
  reason?: string
  attempts?: Array<{ symbol: string; planned: number | null; filled: number | null; reason: string }>
  summary: CostSummary
}
export interface TransactionPreview {
  symbol: string
  side: 'buy' | 'sell' | 'none'
  quantity: number
  price: number | null
  reference: number | null
  referenceSource: 'mid' | 'last' | null
  time: number
  endTime: number
  timeEstimated: boolean
  before: number | null
  target: number | null
  summary: CostSummary
}
export interface CostSymbolRow { lastTime?: number; symbol: string; summary: CostSummary; buy: number; sell: number; quantityIncomplete: boolean }
export interface CostPage<T = CostExecutionRow | CostSymbolRow | CostTrade> {
  data_until?: string | null
  version: string
  summary: CostSummary & { estimated: number }
  successful: number
  noop: number
  count: number
  data: T[]
  next_cursor: string | null
}
export interface CostQuery {
  version: string
  range: PerformanceRange
  dimension: 'execution' | 'symbol' | 'trade' | 'summary'
  sort?: 'time' | 'cost'
  day?: string
  start?: number
  end?: number
  record_id?: number
  symbol?: string
  symbol_search?: string
  side?: 'buy' | 'sell' | 'none'
  limit?: number
  cursor?: string
}
export function selectionQuery(selection: ChartSelection) {
  return selection?.kind === 'execution' ? { record_id: selection.recordId } : selection?.kind === 'day' ? { day: selection.day } : selection?.kind === 'interval' ? { start: selection.start, end: selection.end } : {}
}
export const refreshPerformance = (id: number, rebuild = false) => apiSend('POST', `/account/analysis/${id}/refresh${rebuild ? '?rebuild=true' : ''}`)
export function getPerformanceCosts<T = CostExecutionRow | CostSymbolRow | CostTrade>(id: number, query: CostQuery, signal?: AbortSignal) {
  const params = new URLSearchParams(Object.entries(query).filter(([, value]) => value != null).map(([key, value]) => [key, String(value)]))
  return apiGet<CostPage<T>>(`/account/analysis/${id}/costs?${params}`, signal)
}

export function savePerformanceSettings(id: number, settings: PerformanceSettings) {
  return apiSend<PerformanceSettings>('PATCH', `/account/performance-settings/${id}`, settings)
}

/** Source revision and the last complete native calculation. */
export interface AnalysisMetadata {
  processed_observations?: number
  processed_until?: string | null
  schema_version: 1
  status: 'empty' | 'pending' | 'ready' | 'stale' | 'failed'
  source_version: number
  version: string | null
  logic_version: string
  engine_version: string
  computed_at: string | null
  data_until: string | null
  error: string | null
  retry_at: number | null
}

/** Scalar table transport. Decoders preserve null, zero, precision and field presence. */
export interface AnalysisTable {
  columns: string[]
  rows: unknown[][]
}

export interface AnalysisExecutionSummary {
  record_id: number
  execution_id: string | null
  time_ms: number
  is_success: number | null
  noop: boolean
  has_transactions: boolean
  trade_symbols: string[]
  reason: string | null
  summary: CostSummary
}

// Compact execution_summary from storage. Trade and position details use the record endpoint.
type ExecutionRow = [
  recordId: number, executionId: string | null, timeMs: number, success: number | null,
  noop: boolean, symbols: string[], reason: string | null, value: number | null, cost: number | null,
  lossBp: number | null, coverage: number | null, covered: number, coveredValue: number | null,
  count: number, amountComplete: boolean, fees: Record<string, number>, feeCovered: number, estimated: number,
]

export type AnalysisChartResponse = Omit<AnalysisChart, 'execution_index'> & {
  schema_version: 1
  account_id: number
} & ({ execution_rows: ExecutionRow[] } | { execution_index: AnalysisExecutionSummary[] })

/** A complete lightweight chart. It contains no execution details or holdings. */
export interface AnalysisChart {
  partial?: boolean
  curve_only?: boolean
  quote_gaps?: QuoteGap[]
  target_reviews?: {
    record_id: number
    time_ms: number
    notes: ({ kind: 'held'; symbol?: never } | { kind: 'close_only' | 'confirmed_flat'; symbol: string })[]
  }[]
  version: string
  range: PerformanceRange
  computed_at: string | null
  data_until: string | null
  result: Omit<AccountPerformance, 'executions'>
  daily_costs: Record<string, CostSummary>
  events: { time: string; tag: string; text: string; executionId: string | null }[]
  event_count: number
  execution_index: AnalysisExecutionSummary[]
  external_trades?: RepairTrade[]
  contributions?: ContributionObservation[]
}

export type AnalysisDisplay = AnalysisChart

export interface AnalysisDetailQuery {
  version: string
  record_id: number
  limit?: number
  offset?: number
}

export interface AnalysisExecutionDetail {
  schema_version: 1
  version: string
  record_id: number
  header: Record<string, unknown>
  summary: Record<string, unknown>
  tables: Record<'positions' | 'attempts' | 'transactions' | 'transaction_fees' | 'symbols', AnalysisTable>
  next_offset: number | null
  total: number
  next_offsets?: Partial<Record<'positions' | 'attempts' | 'transactions' | 'transaction_fees' | 'symbols', number | null>>
}

function analysisQuery(query: object): string {
  return new URLSearchParams(Object.entries(query).filter(([, value]) => value != null).map(([key, value]) => [key, String(value)])).toString()
}

type FeePreview = Pick<AccountPerformance, 'points' | 'simulation_opening'> & { samples: [number, number][] }
export function previewFees(id: number, query: { version: string; range: PerformanceRange; fee_rate: number; symbol?: string; target: boolean }, signal: AbortSignal) {
  return apiGet<FeePreview>(`/account/analysis/${id}/fee-preview?${analysisQuery(query)}`, signal)
}
export const getAnalysisStatus = (id: number, signal?: AbortSignal) => apiGet<AnalysisMetadata>(`/account/analysis/${id}/status`, signal)
export const getAnalysisChart = (id: number, snapshotId: string, range: PerformanceRange, signal?: AbortSignal, curveOnly = false) => apiGet<AnalysisChartResponse>(`/account/analysis/${id}?${analysisQuery({ version: snapshotId, range, ...(curveOnly ? { curve_only: true } : { compact: true }) })}`, signal)
export const getAnalysisExecutionDetail = (id: number, query: AnalysisDetailQuery, signal?: AbortSignal) => {
  const { record_id: recordId, ...params } = query
  return apiGet<AnalysisExecutionDetail>(`/account/analysis/${id}/execution/${recordId}?${analysisQuery(params)}`, signal)
}

export interface ContributionObservation {
  idx: number
  symbol: string
  product: string
  currency: string | null
  gross_pnl: number | null
  fee: number
  fee_missing: number
  issues: number
  trades: number
}

export interface QuoteGap { time: string; symbol: string; record_id: number }

export interface RepairRow {
  uncollected?: boolean
  reconstructed?: number
  fee_key?: string
  action?: string
  count?: number
  currency?: string
  source?: 'position' | 'account' | 'settlement' | 'missing'
  record_id: number
  time: string
  symbol: string | null
  original: number | null
  corrected: number | null
}

export interface RepairTrade {
  history?: { record_id: number; trade_id: string; fee: number; fee_currency: string; realized: number; price_currency: string }
  settlement_day?: string
  settlement_fee?: number | null
  order_sys_id?: string | null
  multiplier: number
  key: string
  time: string
  symbol: string
  direction: 'BUY' | 'SELL'
  offset: string
  volume: number
  price: number
}

export function queryTradeCandidates(id: number, version: string, range: PerformanceRange, signal: AbortSignal) {
  return apiSend<{ trades: RepairTrade[] }>('POST', `/account/analysis/${id}/trade-candidates`, { version, range }, signal)
}

export interface SettlementItem {
  id: string
  kind: 'asset' | 'fee' | 'trade' | 'flow'
  downloaded_at_us: number
  conflict?: boolean
  day: string
  key: string
  amount: number
  previous: number | null
  direction: '0' | '1'
  offset: string
  price: number
  volume: number
}

export interface IncomeItem {
  id: string
  key: string
  entry_type: 'fee' | 'flow' | 'realized' | 'funding' | 'rebate' | 'other'
  category: string
  occurred_at: string
  symbol: string
  trade_id: string
  currency: string
  amount: number
  previous: number | null
  rate: number
  rate_at_us?: number | null
  undo?: boolean
  value_currency: string
  status: string
  conflict: boolean
  selectable: boolean
}

export interface StatementScope {
  preview_id?: string
  settlement_days: string[]
  local_days?: string[]
  income_statement?: boolean
  remote_start?: string
}

export type RepairProgress = { done: number; total: number }

export async function repairHistory(id: number, chart: AnalysisChart, kind: 'quotes' | 'trades', record_ids: number[] | null, symbol: string | null, signal: AbortSignal, report: (progress: RepairProgress | null) => void) {
  const path = `/account/analysis/${id}/repair-history`
  const run = crypto.randomUUID()
  const reader = new AbortController()
  const poll = async () => {
    try {
      const progress = await apiGet<RepairProgress | null>(`${path}/${run}`, reader.signal)
      if (progress?.total && !reader.signal.aborted) report(progress)
    } catch {
      // 进度读取失败不重发修复请求，最终结果以原请求为准。
      if (!reader.signal.aborted) report(null)
      return
    }
    if (!reader.signal.aborted) timer = window.setTimeout(poll, 500)
  }
  let timer = window.setTimeout(poll, 400)
  try {
    return await apiSend<{ applied: number; remaining: number }>('POST', `${path}?progress_id=${run}`,
      { version: chart.version, range: chart.range, kind, record_ids, symbol }, signal)
  } finally {
    window.clearTimeout(timer)
    reader.abort()
  }
}

export function previewStatement(id: number, chart: Pick<AnalysisChart, 'version' | 'range'>, preview_id: string, day: string, signal: AbortSignal, refresh: boolean, automatic = false) {
  return apiSend<{ found: boolean; items: SettlementItem[]; income?: IncomeItem[]; conflicts: number; excluded?: number }>('POST', `/account/analysis/${id}/settlement-preview`,
    { version: chart.version, range: chart.range, preview_id, day, refresh, automatic }, signal)
}

export function getPerformanceRepairs(id: number, version: string, range: PerformanceRange, signal: AbortSignal) {
  return apiGet<StatementScope & { rows: RepairRow[]; trades: RepairTrade[] | null; deferred?: boolean }>(`/account/analysis/${id}/repairs?${analysisQuery({ version, range, view: 'initial' })}`, signal)
}

export function getRepairRows(id: number, version: string, range: PerformanceRange, signal: AbortSignal) {
  return apiGet<{ rows: RepairRow[] }>(`/account/analysis/${id}/repairs?${analysisQuery({ version, range, view: 'rows' })}`, signal)
}

export function savePerformanceRepairs(id: number, version: string, range: PerformanceRange, edits: Array<{ row: RepairRow; value: number | null }>, trades: string[], removeTrades: string[], settlements: string[], preview_id?: string) {
  const fees = edits.filter(({ row }) => row.fee_key).map(({ row, value }) => ({ record_id: row.record_id, fee_key: row.fee_key, amount: value }))
  const quotes = edits.filter(({ row }) => !row.fee_key && row.symbol !== null).map(({ row, value }) => ({ time: row.time, symbol: row.symbol, price: value }))
  const assets = edits.filter(({ row }) => row.symbol === null).map(({ row, value }) => ({ time: row.time, total_asset: value }))
  return apiSend('POST', `/account/analysis/${id}/quotes`, { version, range, quotes, assets, fees, trades, remove_trades: removeTrades, settlements, preview_id })
}
