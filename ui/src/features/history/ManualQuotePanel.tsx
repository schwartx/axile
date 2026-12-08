import { useMemo, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { StepperNumberInput } from '@/components/ui/StepperNumberInput'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { shanghaiLabel } from '@/features/history/costs'
import type { ChartSelection } from '@/features/history/chartModel'
import { savePerformanceQuotes, type AnalysisChart, type QuoteGap } from '@/lib/api/performance'

function quoteTime(time: string) {
  const fraction = time.split('.')[1]?.replace(/Z$/, '').replace(/0+$/, '')
  return shanghaiLabel(time) + (fraction ? `.${fraction}` : '')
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
  const gaps = useMemo(() => (chart.quote_gaps ?? []).filter(gap =>
    (!symbol || gap.symbol === symbol) && selected(gap, selection)), [chart.quote_gaps, symbol, selection])
  const days = useMemo(() => {
    const groups = new Map<string, { gap: QuoteGap; time: string }[]>()
    for (const gap of gaps) {
      const [day, time] = quoteTime(gap.time).split(' ')
      const row = { gap, time }
      const rows = groups.get(day)
      if (rows) rows.push(row)
      else groups.set(day, [row])
    }
    return Array.from(groups)
  }, [gaps])
  if (saved) return <p role="status" className="text-xs text-ink-2">行情已保存，正在重算绩效</p>
  if (!gaps.length) return null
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
    <CenteredModal open={open} title="补录缺失行情"
      subtitle={<>
        <p className="text-xs text-ink-2">补录价格后，将重算历史绩效。</p>
        {accountName && <p className="mt-1 text-xs text-ink-3 [overflow-wrap:anywhere]">{accountName}</p>}
      </>}
      onClose={() => setOpen(false)} closeDisabled={saving} widthClassName="w-[560px] max-h-[min(760px,86dvh)]" scrollBody={false}
      footer={<div className="mx-[22px] flex flex-wrap items-center justify-end gap-2 border-t border-line py-3 text-sm">
        <span className="mr-auto whitespace-nowrap text-xs font-medium text-warn">已填 {quotes.length} / {gaps.length} 条</span>
        <button disabled={saving} onClick={() => setOpen(false)} className="rounded-[7px] border border-line px-3 py-2 text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45">取消</button>
        <button disabled={!canSave} onClick={() => void save()} className="whitespace-nowrap rounded-[7px] bg-accent px-3 py-2 font-semibold text-surface focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:opacity-45">{saving ? '保存中…' : '保存并重算'}</button>
      </div>}>
      <div className="quiet-scrollbar isolate min-h-0 flex-1 overflow-auto overscroll-contain border-t border-line">
        <table className="w-full table-fixed text-left text-xs tabular-nums">
          <thead className="sticky top-0 z-10 bg-surface text-ink-3">
            <tr className="h-8">
              <th scope="col" className="px-2 py-2 font-normal">合约<span className="sm:hidden">与时间</span></th>
              <th scope="col" className="hidden w-[34%] px-2 py-2 font-normal sm:table-cell">时间</th>
              <th scope="col" className="w-[152px] px-2 py-2 font-normal">补录价格</th>
            </tr>
          </thead>
          {days.map(([day, rows]) => (
            <tbody key={day}>
              <tr className="sticky top-8 z-[1] bg-surface">
                {[2, 3].map(columns => <th key={columns} scope="rowgroup" colSpan={columns}
                  className={`p-0 text-left font-medium ${columns === 2 ? 'sm:hidden' : 'hidden sm:table-cell'}`}>
                  <div className="flex items-center justify-between gap-2 rounded-md bg-fill px-2 py-1.5">
                    <time dateTime={day}>{day}</time>
                    <span className="font-normal text-ink-3">{rows.length} 条</span>
                  </div>
                </th>)}
              </tr>
              {rows.map(({ gap, time }) => <tr key={key(gap)}>
                <td className="break-all px-2 py-2 font-medium">{gap.symbol}
                  <span className="mt-1 block font-normal text-ink-3 sm:hidden">{time}</span>
                </td>
                <td className="hidden px-2 py-2 text-ink-2 sm:table-cell">{time}</td>
                <td className="px-2 py-2 [&>div]:w-fit">
                  <StepperNumberInput size="sm" decimal step={0.01} min={0} exclusiveMin selectOnFocus stepButtonTabIndex={-1} disabled={saving}
                    ariaLabel={`${day} ${time} ${gap.symbol} 行情价`} placeholder="输入价格" value={draft[key(gap)] ?? ''}
                    onChange={value => setDraft(current => ({ ...current, [key(gap)]: value }))} />
                </td>
              </tr>)}
            </tbody>
          ))}
        </table>
      </div>
      {error != null && <ErrorNotice title="行情保存失败" intent="mutation" error={error} />}
    </CenteredModal>
  </>
}
