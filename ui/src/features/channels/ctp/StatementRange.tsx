import { useEffect, useRef, useState } from 'react'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { DatePicker } from '@/components/ui/DatePicker'
import { formatDay, parseDay } from '@/components/ui/datePickerModel'
import { useAccountConnection } from '@/stores/liveConnection'
import { getSettlementStatement, getStatementDays, reviewStatementFlow, type StatementFlow } from './accountToolsApi'

export function StatementRange({ accountId, onLocal, onReview, disabled, expanded = true }: {
  accountId: number; onLocal?: (days: string[]) => void; onReview?: (rows: StatementFlow[]) => void; disabled?: boolean; expanded?: boolean
}) {
  const today = formatDay(Date.now() + 8 * 3600000)
  const [start, setStart] = useState('')
  const [end, setEnd] = useState(today)
  const [status, setStatus] = useState('')
  const [busy, setBusy] = useState(false)
  const [progress, setProgress] = useState<{ done: number; total: number }>()
  const request = useRef<AbortController | null>(null)
  const connection = useAccountConnection(accountId)
  const ready = connection.status === 'ready' && connection.worker_alive !== false
  useEffect(() => {
    if (expanded) return () => request.current?.abort()
  }, [expanded])

  async function run(download: boolean) {
    const controller = new AbortController()
    request.current = controller
    const { signal } = controller
    setBusy(true)
    setProgress(undefined)
    setStatus('正在读取本地日期…')
    onReview?.([])
    try {
      const { local, missing } = await getStatementDays(accountId, signal, download ? start : undefined, end)
      const days = local.filter(day => day >= start && day <= end)
      let absent = 0
      for (const [i, day] of missing.entries()) {
        setStatus(`正在下载 ${day}`)
        setProgress({ done: i, total: missing.length })
        const result = await getSettlementStatement(accountId, day, signal)
        if (result.documents[0]?.downloaded_at_us) {
          days.push(day)
          local.push(day)
          onLocal?.([...local].sort().reverse())
        } else absent++
      }
      const rows: StatementFlow[] = []
      if (onReview) {
        for (const [i, day] of days.sort().reverse().entries()) {
          setStatus(`正在核对 ${day}`)
          setProgress({ done: i, total: days.length })
          const { item } = await reviewStatementFlow(accountId, day, signal)
          if (item) rows.push(item)
        }
        onReview(rows)
      }
      setProgress(current => current && { ...current, done: current.total })
      setStatus(`本地 ${days.length} 天${download ? ' · 新增 ' + (missing.length - absent) + ' 天 · 未获取 ' + absent + ' 天' : ''}${onReview ? ' · 待核对 ' + rows.length + ' 天' : ''}`)
    } catch (cause) {
      setStatus(signal.aborted ? '已停止，已下载的结算单保留' : cause instanceof Error ? cause.message : '获取失败')
    } finally {
      request.current = null
      setBusy(false)
    }
  }

  function reset() {
    setProgress(undefined)
    setStatus('')
    onReview?.([])
  }

  const valid = (!start || parseDay(start) != null) && parseDay(end) != null && start <= end && end <= today
  return <div className="my-3 space-y-2 text-xs text-ink-2">
    <fieldset disabled={busy || disabled} className="flex flex-wrap items-center gap-2 disabled:opacity-50">
      <DatePicker ariaLabel="结算单开始日期" value={start} max={end} onChange={value => { reset(); setStart(value) }} />
      至
      <DatePicker ariaLabel="结算单结束日期" value={end} min={start} max={today} onChange={value => { reset(); setEnd(value) }} />
      {onReview && <button type="button" disabled={!valid} className="min-h-8 text-accent disabled:opacity-50" onClick={() => void run(false)}>核对本地结算单</button>}
      <button type="button" disabled={!start || !valid || !ready} className="min-h-8 rounded-md border border-line px-2 hover:bg-fill disabled:opacity-50" onClick={() => void run(true)}>
        {onReview ? '补齐并核对' : '下载缺失交易日'}
      </button>
    </fieldset>
    <div role="status" className="flex items-center justify-between gap-2 tabular-nums">
      <span className="break-words">{status || (onReview ? '开始日期留空可核对全部本地结算单。' : '按交易日倒序下载，跳过已保存的日期。')}
        {!ready && ' 连接账户后可下载缺失日期。'}</span>
      {progress && <span className="ml-auto shrink-0">{progress.done} / {progress.total}</span>}
      {busy && <button type="button" className="shrink-0 text-accent" onClick={() => request.current?.abort()}>停止</button>}
    </div>
    {progress && <StatementProgress label="结算单处理进度" {...progress} />}
  </div>
}
