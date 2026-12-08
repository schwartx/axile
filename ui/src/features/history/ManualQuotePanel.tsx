import { useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { shanghaiLabel } from '@/features/history/costs'
import type { ChartSelection } from '@/features/history/chartModel'
import { savePerformanceQuotes, type AnalysisChart, type QuoteGap } from '@/lib/api/performance'

function quoteTime(time: string) {
  const fraction = time.split('.')[1]?.replace(/Z$/, '').replace(/0+$/, '')
  return shanghaiLabel(time).slice(11) + (fraction ? `.${fraction}` : '')
}

function selected(gap: QuoteGap, selection: ChartSelection) {
  if (!selection) return true
  if (selection.kind === 'execution') return gap.record_id === selection.recordId
  if (selection.kind === 'day') return shanghaiLabel(gap.time).startsWith(selection.day)
  const time = Date.parse(gap.time)
  return time > selection.start && time <= selection.end
}

export function ManualQuotePanel({ chart, accountId, accountName, symbol, selection, onSaved }: {
  chart: AnalysisChart; accountId: number; accountName?: string; symbol: string | null; selection: ChartSelection; onSaved: () => void
}) {
  const [open, setOpen] = useState(false)
  const [draft, setDraft] = useState<Record<string, string>>({})
  const [saving, setSaving] = useState(false)
  const [saved, setSaved] = useState(false)
  const [error, setError] = useState<unknown>(null)
  const gaps = (chart.quote_gaps ?? []).filter(gap => (!symbol || gap.symbol === symbol) && selected(gap, selection))
  if (saved) return <p role="status" className="text-xs text-ink-2">行情已保存，正在重算绩效</p>
  if (!gaps.length) return null
  const byDay = new Map<string, QuoteGap[]>()
  for (const gap of gaps) {
    const day = shanghaiLabel(gap.time).slice(0, 10)
    const rows = byDay.get(day)
    if (rows) rows.push(gap)
    else byDay.set(day, [gap])
  }
  const key = (gap: QuoteGap) => `${gap.record_id}:${gap.symbol}`
  const quotes = gaps.filter(gap => draft[key(gap)]?.trim()).map(gap => ({ time: gap.time, symbol: gap.symbol, price: Number(draft[key(gap)]) }))
  const canSave = !saving && quotes.length > 0 && quotes.every(q => Number.isFinite(q.price) && q.price > 0)
  const save = async () => {
    if (!canSave) return
    setSaving(true)
    setError(null)
    try {
      await savePerformanceQuotes(accountId, chart.version, chart.range, quotes)
      setOpen(false)
      setSaved(true)
      onSaved()
    } catch (cause) { setError(cause) }
    finally { setSaving(false) }
  }
  return <>
    <span className="inline-flex items-center gap-2 text-sm text-warn">缺 {gaps.length} 条行情
      <button className="min-h-7 text-accent hover:underline" onClick={() => { setError(null); setDraft({}); setOpen(true) }}>补录</button>
    </span>
    <CenteredModal open={open} title="补录行情" subtitle={[accountName, `共 ${gaps.length} 条待补`].filter(Boolean).join(' · ')}
      onClose={() => setOpen(false)} closeDisabled={saving} widthClassName="w-[520px]"
      footer={<div className="flex items-center gap-3 border-t border-line px-[22px] py-3 text-sm">
        <span className="mr-auto text-ink-3">已填 {quotes.length} / {gaps.length} 条</span>
        <button disabled={saving} onClick={() => setOpen(false)} className="rounded border border-line px-3 py-2">取消</button>
        <button disabled={!canSave} onClick={() => void save()} className="rounded bg-ink-1 px-3 py-2 text-surface disabled:opacity-45">{saving ? '保存中…' : '保存并重算'}</button>
      </div>}>
      <table className="w-full text-left text-sm tabular-nums">
        <thead className="text-ink-3"><tr><th>轮次时间</th><th>合约</th><th>行情价</th></tr></thead>
        {Array.from(byDay).map(([day, rows]) => <tbody key={day}>
          <tr><th colSpan={3} className="pt-3 pb-1 text-xs font-medium text-ink-2">{day}</th></tr>
          {rows.map(gap => <tr key={key(gap)} className="border-t border-line"><td>{quoteTime(gap.time)}</td>
            <td className="break-all px-2">{gap.symbol}</td><td className="w-1/3 py-1">
              <input type="number" step="any" min="0" disabled={saving} aria-label={`${shanghaiLabel(gap.time)} ${gap.symbol} 行情价`}
                className="w-full rounded border border-border-strong bg-surface px-2 py-1 text-right" value={draft[key(gap)] ?? ''}
                onChange={event => setDraft({ ...draft, [key(gap)]: event.target.value })} />
            </td></tr>)}
        </tbody>)}
      </table>
      {error != null && <ErrorNotice title="行情保存失败" intent="mutation" error={error} />}
    </CenteredModal>
  </>
}
