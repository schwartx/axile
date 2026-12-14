import { useEffect, useState } from 'react'
import { previewStatement, type AnalysisChart, type SettlementItem, type StatementScope } from '@/lib/api/performance'

const empty = { done: 0, missing: 0, skipped: 0, conflicts: 0, items: [] as SettlementItem[] }

export function useSettlementRepair(accountId: number, chart: AnalysisChart, request: AbortController | null, ready: boolean) {
  const [scope, setScope] = useState<StatementScope>({ settlement_days: [] })
  const [limit, setLimit] = useState(0)
  const [progress, setProgress] = useState(empty)
  const [running, setRunning] = useState(false)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const [checked, setChecked] = useState<string[]>([])
  const total = Math.min(limit || scope.settlement_days.length, scope.settlement_days.length)
  const day = scope.settlement_days[progress.done]
  const complete = progress.done === total
  const preview = scope.preview_id
  const reset = (next: StatementScope) => {
    setScope(next)
    setProgress(empty)
    setChecked([])
    setError('')
    setLimit(0)
    setPending(false)
    setRunning(false)
  }
  useEffect(() => {
    if (!request || !preview || !running || !ready || pending || complete) return
    const { signal } = request
    // Only start the next day after the current reply. Stopping retains that reply.
    const timer = window.setTimeout(async () => {
      if (signal.aborted) return
      setPending(true)
      try {
        const result = await previewStatement(accountId, chart, preview, day, signal)
        if (signal.aborted) return
        setProgress(prev => ({
          ...prev, done: prev.done + 1, missing: prev.missing + Number(!result.found),
          conflicts: prev.conflicts + result.conflicts, items: [...prev.items, ...result.items],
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
    }, 0)
    return () => window.clearTimeout(timer)
  }, [accountId, chart, request, preview, running, ready, pending, complete, day, progress.done, total])

  const toggle = (items: SettlementItem[], value: boolean) => {
    const ids = new Set(items.map(item => item.id))
    setChecked(prev => value ? [...new Set([...prev, ...ids])] : prev.filter(id => !ids.has(id)))
  }
  return { reset, preview, progress, limit, setLimit, running, pending, ready, day, total, complete,
    busy: running || pending, checked, toggle, error, stop: () => setRunning(false),
    skip: () => {
      setError('')
      setProgress(prev => ({ ...prev, done: prev.done + 1, skipped: prev.skipped + 1 }))
      setRunning(progress.done + 1 < total)
    },
    start: () => { setError(''); setRunning(true) }, days: scope.settlement_days }
}
