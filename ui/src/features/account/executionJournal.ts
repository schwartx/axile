import { executionOutcome, executionRecordSummary } from '@/features/account/executionOutcome'
import type { ExecuteRecord } from '@/types/api'
import type { AccountActivity } from '@/lib/api/accounts'
import { buildRecentActivity, recentRowText } from '@/features/account/recent'
import { dict } from '@/features/account/executionValues'
import { combineCosts, summarizeCosts, shanghaiLabel, shanghaiTime, type CostTrade, type CostSummary } from '@/features/history/costs'
export { activityWindowQuery, loadJournal, type TimeWindow } from '@/features/account/journalActivity'
export { dict, number, sideOf } from '@/features/account/executionValues'

export type JournalRange = '7' | '30' | '90' | 'custom'
export interface JournalTrade extends CostTrade { key: string; executionId: string | null; slippageBps: number | null }
export interface Quality { value: number; nTrades: number; slippage: number | null; coverage: number; amountComplete: boolean }
export interface JournalExecution {
  record?: ExecuteRecord
  key: string; recordId: number | null; time: string; executionId: string | null
  status: string; warning: boolean; description: string; symbols: string[]
  repeatKey?: string | null
  trades: JournalTrade[]; summary: CostSummary | null; durationSec: number | null
}
export interface JournalSymbol extends Quality { symbol: string; lastTime: number; trades: JournalTrade[]; summary: CostSummary }
export const journalAmount = (value: number) => value.toLocaleString('zh-CN', { maximumFractionDigits: 2 })
export const journalTime = (value: string) => value.replace('T', ' ').slice(0, 16)

/** 休市展示仍归入已有筛选分类，不落入执行失败。 */
export function matchesJournalStatus(row: Pick<JournalExecution, 'status'>, filter: string): boolean {
  if (filter === '全部状态' || row.status === filter) return true
  if (filter === '已跳过' && row.status === '休市跳过') return true
  return filter === '执行不到位' && row.status === '部分品种休市 · 执行未全部完成'
}

export const journalTrade = (trade: CostTrade, key: string): JournalTrade => ({ ...trade, key, executionId: trade.execution_id ?? null, slippageBps: trade.lossBp })
export function qualityOf(trades: JournalTrade[]): Quality {
  const s = summarizeCosts(trades)
  return { value: s.value ?? 0, nTrades: s.count, slippage: s.lossBp, coverage: s.coverage ?? 0, amountComplete: s.amountComplete }
}

/** 日历筛选固定上海时区，结束日包含全天。 */
export function journalWindow(range: JournalRange, from: string, to: string, now = new Date()) {
  const today = new Date(+now + 8 * 3600000).toISOString().slice(0, 10)
  const first = range === 'custom' ? from : today
  const last = range === 'custom' ? to : today
  const valid = (day: string) => /^\d{4}-\d{2}-\d{2}$/.test(day) && Number.isFinite(shanghaiTime(`${day}T00:00:00`)) && new Date(shanghaiTime(`${day}T00:00:00`) + 8 * 3600000).toISOString().slice(0, 10) === day
  if (!valid(first) || !valid(last)) return null
  const start = shanghaiTime(`${first}T00:00:00`) - (range === 'custom' ? 0 : (Number(range) - 1) * 86400000)
  const end = shanghaiTime(`${last}T00:00:00`) + 86400000
  return start < end ? { start, end } : null
}

/** 仅明确无成交的正常 NOOP 可折叠；异常、委托和未知成交保持逐条可见。 */
export function journalRepeatKey(record: unknown, tradeCount: number | null, summary: CostSummary | null): string | null {
  const view = executionOutcome(record)
  const head = dict(record), raw = dict(head.raw_result ?? head.result ?? record)
  const results = Object.values(dict(raw.symbol_results)).map(dict)
  if (view.state !== 'NOOP' || view.warning || tradeCount !== 0 || summary?.count !== 0 || view.sessionScope === 'partial'
    || head.error || raw.error || results.some(result => result.error || !['NOOP', 'SUCCEEDED'].includes(String(result.status))
      || (Array.isArray(result.orders) && result.orders.length) || (Array.isArray(result.trades) && result.trades.length))) return null
  return JSON.stringify([raw.execution_kind ?? head.execution_kind ?? 'rebalance', view.sessionScope, raw.reason_code ?? head.reason_code ?? null, raw.outcome_reason ?? head.outcome_reason ?? null])
}

/** 在完整时间线识别连续段，避免筛选或其他排序把被异常隔开的记录拼在一起。 */
export function groupJournalExecutions(rows: JournalExecution[], timeline: JournalExecution[] = rows): JournalExecution[][] {
  const runs = new Map<string, string>()
  let previous: JournalExecution | undefined, run = ''
  for (const row of timeline) {
    if (!row.repeatKey || row.repeatKey !== previous?.repeatKey) run = row.key
    runs.set(row.key, run)
    previous = row
  }
  const groups: JournalExecution[][] = []
  for (const row of rows) {
    const last = groups.at(-1)
    if (row.repeatKey && last && runs.get(last[0].key) === runs.get(row.key)) last.push(row)
    else groups.push([row])
  }
  return groups
}

export function journalDaySections(groups: JournalExecution[][], byDay: boolean, count: number, collapsed: ReadonlySet<string>) {
  const sections = new Map<string, JournalExecution[][]>()
  let visible = 0
  for (const group of groups) {
    let part: JournalExecution[] | undefined
    let previousDay: string | undefined
    for (const row of group) {
      const day = byDay ? shanghaiLabel(row.time).slice(0, 10) : ''
      if (day !== previousDay) {
        previousDay = day
        const section = sections.get(day)
        if (collapsed.has(day) && section) continue
        if (++visible > count) return { sections, more: true }
        const rows = section ?? []
        sections.set(day, rows)
        part = undefined
        if (!collapsed.has(day)) {
          part = []
          rows.push(part)
        }
      }
      if (!collapsed.has(day)) part?.push(row)
    }
  }
  return { sections, more: false }
}

export interface DaySummary {
  records: number; failed: number; partial: number; closed: number; costs: CostSummary | null; duration: number | null; timed: number
}

function isMarketClosed(row: JournalExecution) {
  return row.repeatKey?.startsWith('skip:') || row.status === '休市跳过' || row.status === '非交易时段 · 本次已跳过'
}

export function journalDaySummaries(rows: JournalExecution[]) {
  const days = new Map<string, DaySummary>()
  for (const row of rows) {
    const day = shanghaiLabel(row.time).slice(0, 10)
    const existing = days.get(day)
    const summary = existing ?? { records: 0, failed: 0, partial: 0, closed: 0, costs: row.summary, duration: null, timed: 0 }
    if (existing) summary.costs = existing.costs && row.summary ? combineCosts([existing.costs, row.summary]) : null
    summary.records++
    if (row.status === '执行失败') summary.failed++
    if (row.status === '执行未全部完成' || matchesJournalStatus(row, '执行不到位')) summary.partial++
    if (isMarketClosed(row)) summary.closed++
    if (row.durationSec != null) {
      summary.duration = (summary.duration ?? 0) + row.durationSec
      summary.timed++
    }
    days.set(day, summary)
  }
  return days
}

export interface QuietCounts { noop: number; closed: number }

/** 先按完整筛选结果计数，再分页；只有静默记录的日期也保留展开入口。 */
export function quietJournal(rows: JournalExecution[], byDay: boolean, revealed: ReadonlySet<string>, selectedRecord?: number | null) {
  const counts = new Map<string, QuietCounts>()
  const groups: JournalExecution[][] = []
  const placeholders = new Set<string>()
  let previousDay: string | undefined
  for (const row of rows) {
    const day = byDay ? shanghaiLabel(row.time).slice(0, 10) : ''
    const first = day !== previousDay
    previousDay = day
    if (row.repeatKey && !row.warning && !(selectedRecord != null && row.recordId === selectedRecord)) {
      const totals = counts.get(day) ?? { noop: 0, closed: 0 }
      if (isMarketClosed(row)) totals.closed++
      else totals.noop++
      counts.set(day, totals)
      if (!revealed.has(day)) {
        if (byDay && first) {
          placeholders.add(row.key)
          groups.push([row])
        }
        continue
      }
    }
    groups.push([row])
  }
  return { counts, groups, placeholders }
}

/** 每次执行保留原始身份；重复段仅在展示层折叠。 */
export function journalExecutions(activity: AccountActivity[]): JournalExecution[] {
  return activity.map((a) => {
    const recent = buildRecentActivity([a], { fetchLimit: 2 }).rows[0]
    const record = a.kind === 'execution' ? a.record : null
    const view = record ? executionOutcome(record) : null
    const warning = view?.warning ?? (recent.type === 'skip' && recent.warning)
    const status = view?.title ?? '已跳过'
    const symbols = record ? Object.keys(dict(record.symbol_results)) : []
    return {
      key: a.kind === 'execution' ? `execution:${record?.id ?? record?.execution_id}` : `skip:${a.id}`,
      time: a.occurred_at, executionId: record?.execution_id ?? null, status,
      warning,
      repeatKey: record ? journalRepeatKey(record, record.trade_count, record.summary)
        : a.kind === 'schedule_skip' && !warning && a.reason_code.startsWith('CALENDAR.') ? `skip:${a.reason_code}` : null,
      description: record ? executionRecordSummary(record, record.trade_count) : recentRowText(recent),
      symbols, trades: [], summary: record ? record.summary : summarizeCosts([]), recordId: record?.id ?? null, durationSec: record?.duration_sec ?? null,
    }
  })
}

export function journalSymbols(executions: JournalExecution[], keyword: string): JournalSymbol[] {
  const groups = new Map<string, JournalTrade[]>()
  for (const execution of executions) for (const trade of execution.trades) {
    if (!trade.symbol.toLowerCase().includes(keyword.trim().toLowerCase())) continue
    const group = groups.get(trade.symbol) ?? []
    group.push(trade)
    groups.set(trade.symbol, group)
  }
  return [...groups].map(([symbol, trades]) => {
    trades.sort((a, b) => b.time - a.time)
    return { symbol, trades, lastTime: trades[0].time, summary: summarizeCosts(trades), ...qualityOf(trades) }
  })
}
