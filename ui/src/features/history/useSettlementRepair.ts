import { useEffect, useState } from 'react'
import type { DateRange } from '@/components/ui/dateRangeModel'
import { previewStatement, type AnalysisChart, type IncomeItem, type SettlementItem, type StatementScope } from '@/lib/api/performance'

const empty = { done: 0, missing: 0, skipped: 0, conflicts: 0, excluded: 0, items: [] as SettlementItem[], income: [] as IncomeItem[] }

export function useSettlementRepair(accountId: number, chart: Pick<AnalysisChart, 'version' | 'range'>, request: AbortController | null, ready: boolean) {
  const [scope, setScope] = useState<StatementScope>({ settlement_days: [] })
  const [selection, setDates] = useState<DateRange | null>(null)
  const [progress, setProgress] = useState(empty)
  const [running, setRunning] = useState(false)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const [checked, setChecked] = useState<string[]>([])
  const [localOnly, setLocalOnly] = useState<boolean | null>(null)
  const [refresh, setRefresh] = useState(false)
  const local = new Set(scope.local_days)
  const available = scope.settlement_days
  const dates = selection ?? { from: available.at(-1) ?? '', to: available[0] ?? '' }
  const range = available.filter(d => d >= dates.from && d <= dates.to)
  const cached = range.filter(d => local.has(d))
  const days = (localOnly ?? !ready) ? cached : range
  const total = days.length
  const day = days[progress.done]
  const complete = progress.done === total
  const income = !!scope.income_statement
  const reload = refresh && !(localOnly ?? !ready) && local.has(day) && day >= (scope.remote_start ?? '')
  const remote = income && (reload || !local.has(day))
  const canQuery = ready || (local.has(day) && !reload)
  const preview = scope.preview_id
  const reset = (next: StatementScope) => {
    setLocalOnly(null)
    setRefresh(false)
    setScope(next)
    setProgress(empty)
    setChecked([])
    setError('')
    setDates(null)
    setPending(false)
    setRunning(false)
  }
  useEffect(() => {
    if (!request || !preview || !running || !canQuery || pending || complete) return
    const { signal } = request
    // Only start the next day after the current reply. Stopping retains that reply.
    const timer = window.setTimeout(async () => {
      if (signal.aborted) return
      setPending(true)
      try {
        const result = await previewStatement(accountId, chart, preview, day, signal, reload)
        if (signal.aborted) return
        setProgress(prev => ({
          ...prev, done: prev.done + 1, missing: prev.missing + Number(!result.found),
          excluded: prev.excluded + (result.excluded ?? 0), conflicts: prev.conflicts + result.conflicts,
          items: [...prev.items, ...result.items],
          income: result.income ? [...prev.income, ...result.income] : prev.income,
        }))
        if (progress.done + 1 === total) setRunning(false)
      } catch (cause) {
        if (!signal.aborted) {
          setError(cause instanceof Error ? cause.message : '查询失败')
          setRunning(false)
        }
      } finally {
        if (!signal.aborted) setPending(false)
      }
    }, remote && progress.done ? 1000 : 0)
    return () => window.clearTimeout(timer)
  }, [reload, remote, accountId, chart, request, preview, running, canQuery, pending, complete, day, progress.done, total])

  const toggle = (items: { id: string }[], value: boolean) => {
    const ids = new Set(items.map(item => item.id))
    setChecked(prev => value ? [...new Set([...prev, ...ids])] : prev.filter(id => !ids.has(id)))
  }
  return { reset, scope, preview, income, refresh, setRefresh, progress, dates, setDates, available, running, pending, ready, day, total, complete,
    localCount: cached.length, rangeCount: range.length, canQuery, busy: running || pending, checked, toggle, error, stop: () => setRunning(false),
    skip: () => {
      setError('')
      setProgress(prev => ({ ...prev, done: prev.done + 1, skipped: prev.skipped + 1 }))
      setRunning(progress.done + 1 < total)
    },
    start: () => { setLocalOnly(prev => prev ?? !ready); setError(''); setRunning(true) }, days }
}
