import { useId, useMemo, useState } from 'react'
import { ChevronDown } from 'lucide-react'
import { RecordText } from '@/components/ui/OverflowText'
import { RECORD_ROW, RecordPanel, RecordTable, type RecordColumn } from '@/features/account/RecordTable'
import { operationEvents, type ActivityEvent } from '@/features/account/accountActivityModel'
import type { AccountActivity } from '@/lib/api/orders'
import { useToastStore } from '@/stores/ui'

function EventRow({ event, formatTime }: { event: ActivityEvent; formatTime: (time: string | null) => string }) {
  const [expanded, setExpanded] = useState(false)
  const panelId = useId()
  const copy = async () => {
    const toast = useToastStore.getState().toast
    if (!event.orderId) return
    try { await navigator.clipboard.writeText(event.orderId); toast('订单编号已复制') }
    catch { toast('复制失败，请选中编号手动复制') }
  }
  return <tbody className="border-b border-line" data-activity-record>
    <tr data-activity-row className={RECORD_ROW}>
      <td className="num text-xs text-ink-3"><time dateTime={event.time ?? undefined}>{formatTime(event.time)}</time></td>
      <td className="font-medium"><RecordText text={event.symbol || '账户通知'} /></td>
      <td><RecordText text={event.operation || '未知操作'} /></td>
      <td className={event.warning ? 'text-warn' : 'text-ink-2'}><RecordText text={event.label} /></td>
      <td className="text-ink-2"><RecordText text={event.message || '—'} /></td>
      <td className="sticky right-0 bg-dialog"><button type="button" aria-label={`${expanded ? '收起' : '展开'}记录 ${event.key}`} aria-expanded={expanded} aria-controls={panelId}
        onClick={() => setExpanded(value => !value)} className="flex min-h-8 w-full cursor-pointer items-center justify-end text-ink-3 hover:text-ink-1">
        <ChevronDown size={15} aria-hidden className={`transition-transform duration-200 motion-reduce:transition-none ${expanded ? 'rotate-180' : ''}`} />
      </button></td>
    </tr>
    <tr><td colSpan={6} className="p-0">
      <RecordPanel id={panelId} expanded={expanded}>
        <dl className="grid grid-cols-[88px_minmax(0,1fr)] gap-x-3 gap-y-2 pb-4 text-xs text-ink-2">
          <dt className="text-ink-3">完整原因</dt><dd className="min-w-0 whitespace-pre-wrap break-words">{event.message || '—'}</dd>
          {event.orderId && <><dt className="text-ink-3">订单编号</dt><dd className="flex min-w-0 items-start gap-3"><span className="min-w-0 select-text break-all">{event.orderId}</span><button type="button" aria-label="复制订单编号" onClick={() => void copy()} className="shrink-0 cursor-pointer text-accent">复制</button></dd></>}
        </dl>
      </RecordPanel>
    </td></tr>
  </tbody>
}

/** 独立的操作异常记录，不改变关联委托的状态。 */
export function OperationFailuresTable({ data, formatTime, loading, emptyText }: { data: AccountActivity | null; formatTime: (time: string | null) => string; loading?: boolean; emptyText?: string }) {
  const events = useMemo(() => data ? operationEvents(data) : [], [data])
  const columns: RecordColumn[] = [
    { key: 'time', label: '发生时间', sample: '2026-12-28 23:59:59' },
    { key: 'symbol', label: '品种', sample: 'MA2703', values: () => events.map(event => event.symbol || '账户通知'), maxWidth: 160 },
    { key: 'operation', label: '操作', sample: '撤单', values: () => events.map(event => event.operation ?? '') },
    { key: 'result', label: '结果', sample: '撤单失败 / 待确认', values: () => events.map(event => event.label) },
    { key: 'message', label: '失败原因', grow: 1, sample: '操作结果待确认，请核对交易接口记录', values: () => events.map(event => event.message), maxWidth: 320 },
    { key: 'details', label: '详情' },
  ]
  return <RecordTable columns={columns} kind="event" loading={loading} empty={!events.length} emptyText={emptyText ?? '暂无操作异常'}>
    {events.map(event => <EventRow key={event.key} event={event} formatTime={formatTime} />)}
  </RecordTable>
}
