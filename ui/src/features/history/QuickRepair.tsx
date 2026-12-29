import { ArrowLeftRight, ChartCandlestick, ChevronRight, LoaderCircle, ReceiptText, Wallet } from 'lucide-react'
import { useState } from 'react'
import { JournalEvidenceTable, JournalRecordRow } from '@/components/ui/JournalRecord'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { getPerformanceRepairs, previewStatement, repairHistory, savePerformanceRepairs, type AnalysisChart, type RepairProgress, type StatementScope } from '@/lib/api/performance'
import type { BrokerCapability } from '@/types/api'
import { shanghaiTime } from './costs'
import { assetCoverage, inSelection, selectionLabel, timeLabel, type ChartSelection } from './chartModel'

type Kind = NonNullable<BrokerCapability['history_repair']>[number]
type Props = {
  accountId: number
  chart: AnalysisChart
  symbol: string | null
  selection: ChartSelection
  actions: Kind[]
  signal: AbortSignal
  disabled: boolean
  setSaving: (value: boolean) => void
  onSaved: (message: string) => void
  pendingEdits: number
  manualScope?: StatementScope
  onManual: (assets?: boolean) => void
}

async function repairIncome({ accountId, chart, signal, selection, symbol, setSaving, manualScope }: Props, progress: (label: string, counts?: RepairProgress) => void) {
  const scope = manualScope ?? await getPerformanceRepairs(accountId, chart.version, chart.range, signal)
  const preview = scope.preview_id
  const days = scope.settlement_days.filter(day => {
    if (!selection) return true
    if (selection.kind === 'day') return day === selection.day
    const start = Date.parse(day + 'T00:00:00+08:00')
    return selection.kind === 'interval' && start <= selection.end && start + 86400000 > selection.start
  })
  if (!preview || !days.length) return { applied: 0, remaining: 0, empty: '选区内没有已结束的自然日' }
  const local = new Set(scope.local_days)
  const ids: string[] = []
  let remaining = 0
  let remote = false
  for (const [index, day] of days.entries()) {
    progress(`核对流水 · ${day}`, { done: index, total: days.length })
    if (!local.has(day)) {
      if (remote) await new Promise(resolve => window.setTimeout(resolve, 1000))
      remote = true
    }
    signal.throwIfAborted()
    const result = await previewStatement(accountId, chart, preview, day, signal, false, true)
    for (const item of result.income ?? []) {
      if ((symbol && item.symbol !== symbol) || !inSelection(selection, shanghaiTime(item.occurred_at))) continue
      if (item.selectable && item.entry_type !== 'flow') ids.push(item.id)
      else if (item.selectable || item.conflict) remaining++
    }
  }
  if (ids.length && !signal.aborted) {
    setSaving(true)
    progress('正在保存流水…')
    await savePerformanceRepairs(accountId, chart.version, chart.range, [], [], [], ids, preview)
  }
  return { applied: ids.length, remaining }
}

function TargetReviews({ chart, symbol, selection }: Pick<Props, 'chart' | 'symbol' | 'selection'>) {
  const [open, setOpen] = useState(false)
  const reviews = (chart.target_reviews ?? [])
    .filter(row => inSelection(selection, row.time_ms, row.record_id))
    .map(row => ({ ...row, notes: row.notes.filter(note => !symbol || note.symbol === symbol) }))
    .filter(row => row.notes.length)
  const missing = selection || symbol ? 0 : Math.max(chart.result.skips?.missing_target ?? 0, chart.result.target_skips?.missing_target ?? 0)
  if (!reviews.length && !missing) return null
  const held = reviews.filter(row => row.notes.some(note => note.kind === 'held')).length
  const summary = [
    reviews.length > held && `按确认结果回测 ${reviews.length - held} 次`,
    held > 0 && `沿用持仓 ${held} 次`,
  ].filter(Boolean).join(' · ')
  return <div className="mx-5 border-t border-line text-xs text-ink-2">
    {missing > 0 && <p className="py-3 text-warn">缺少回测目标 {missing} 次，请核对原始执行记录。行情和流水无法补全目标。</p>}
    {reviews.length > 0 && <JournalRecordRow open={open} onToggle={() => setOpen(!open)} label="回测目标处理明细"
      panelId="replay-target-reviews" rowLayout="flex flex-wrap justify-between gap-2 py-3"
      time={<span className="text-sm font-medium text-ink-1">回测目标</span>}
      details={<div className="quiet-scrollbar max-h-48 overflow-auto">
        <JournalEvidenceTable label="回测目标处理记录" className="w-full text-left text-xs [&_td]:py-1.5 [&_td]:pr-2 [&_th]:pb-1.5">
          <thead className="text-ink-3"><tr><th>执行时间</th><th>品种</th><th>回测处理</th></tr></thead>
          <tbody>{reviews.flatMap(row => row.notes.map(note => <tr key={`${row.record_id}:${note.symbol ?? note.kind}`}>
            <td className="tabular-nums">{timeLabel(row.time_ms)}</td>
            <td className="break-all">{note.symbol ?? '整轮'}</td>
            <td>{note.kind === 'held' ? '持仓待确认，未下单，沿用原持仓' : note.kind === 'confirmed_flat' ? '已确认空仓，保留其他品种目标' : '反向开仓低于最低金额，仅平仓'}</td>
          </tr>))}</tbody>
        </JournalEvidenceTable>
      </div>}>
      <span className="tabular-nums text-ink-2">{summary}</span>
    </JournalRecordRow>}
  </div>
}

export function QuickRepair(props: Props) {
  const { accountId, chart, selection, symbol, actions, signal, pendingEdits, setSaving, onManual, onSaved } = props
  // 快捷保存会切换绩效版本，不能覆盖尚未提交的手工修正。
  const disabled = props.disabled || pendingEdits > 0
  const [running, setRunning] = useState<Kind | null>(null)
  const [status, setStatus] = useState('')
  const [counts, setCounts] = useState<RepairProgress>()
  const progress = (label: string, value?: RepairProgress) => {
    setStatus(label)
    setCounts(value)
  }
  const [error, setError] = useState<unknown>(null)
  const gaps = chart.quote_gaps?.filter(g => (!symbol || g.symbol === symbol) && inSelection(selection, shanghaiTime(g.time), g.record_id)) ?? []
  const { missing, uncollected } = assetCoverage(chart.result)
  const options = [
    { kind: 'quotes', icon: ChartCandlestick, name: '历史行情', label: '修复行情', unavailable: !gaps.length,
      hint: '仅补缺失行情，按执行前上一分钟的收盘价估算。' },
    { kind: 'trades', icon: ArrowLeftRight, name: '成交明细', label: '修复成交', unavailable: false,
      hint: '按委托号核对逐笔成交，数量和均价一致才补录。' },
    { kind: 'income', icon: ReceiptText, name: '损益流水', label: '修复流水', unavailable: selection?.kind === 'execution',
      hint: selection?.kind === 'execution' ? '选择一天或一段时间后可核对流水。' : '核对手续费、资金费和返佣，缺少汇率时按历史行情估算。' },
  ] as const
  const run = async (kind: Kind) => {
    if (running || disabled) return
    setRunning(kind)
    setSaving(kind !== 'income')
    setError(null)
    const reading = { quotes: '正在读取历史行情…', trades: '正在核对委托和成交…', income: '正在读取流水…' }[kind]
    progress(reading)
    try {
      const ids = !selection || kind === 'income' ? null : kind === 'quotes' ? gaps.map(g => g.record_id)
        : chart.execution_index.filter(r => inSelection(selection, r.time_ms, r.record_id)).map(r => r.record_id)
      const result = kind === 'income' ? await repairIncome(props, progress)
        : await repairHistory(accountId, chart, kind, ids, symbol, signal, value => {
          if (!value) progress(reading)
          else if (value.done === value.total) progress('正在保存修复结果…')
          else progress(kind === 'quotes' ? '核对历史行情' : '核对成交', value)
        })
      if (signal.aborted) return
      const unit = { quotes: '条行情', trades: '笔成交', income: '笔流水' }[kind]
      const pending = result.remaining ? ` · ${result.remaining} ${kind === 'trades' ? '笔委托' : unit}待核对` : ''
      if (!result.applied) {
        setStatus(('empty' in result && result.empty ? String(result.empty) : `没有可自动补充的${unit.slice(1)}`) + pending)
        return
      }
      onSaved(`已修复 ${result.applied.toLocaleString()} ${unit}${pending}`)
    } catch (cause) {
      if (!signal.aborted) { setError(cause); setStatus('') }
    } finally {
      setRunning(null)
      setSaving(false)
    }
  }
  const scope = symbol || selection ? [symbol, selectionLabel(selection)].filter(Boolean).join(' · ') : { all: '全部历史', '30': '近 30 天', '90': '近 90 天' }[chart.range]
  return <section aria-label="快捷修复" className="text-sm">
    <div className="flex flex-wrap items-center justify-between gap-1 px-5 pt-4 text-xs text-ink-2">
      <span className="font-medium text-ink-1">{scope}</span>
      {pendingEdits > 0 ? <span className="text-warn">手工修复有 {pendingEdits} 条待保存</span>
        : <span>自动保存并重算，仅影响历史绩效</span>}
    </div>
    <div className="mx-5 divide-y divide-line">
      {options.filter(row => actions.includes(row.kind)).map(({ kind, icon: Icon, name, label, unavailable, hint }) =>
        <div key={kind} className="flex items-center gap-3 py-4">
          <Icon aria-hidden size={18} className="shrink-0 text-ink-2 max-sm:hidden" />
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-baseline gap-x-2">
              <h3 className="font-medium">{name}</h3>
              {kind === 'quotes' && <span className={`text-xs tabular-nums ${gaps.length ? 'text-warn' : 'text-ink-3'}`}>{gaps.length ? `缺失 ${gaps.length.toLocaleString()} 条` : '无缺失'}</span>}
            </div>
            <p className="mt-1 text-xs leading-5 text-ink-2">{hint}</p>
          </div>
          <button type="button" className="inline-flex h-9 w-24 shrink-0 items-center justify-center gap-1 rounded-lg border border-line font-medium text-accent enabled:hover:bg-fill disabled:opacity-50"
            disabled={disabled || !!running || unavailable} onClick={() => void run(kind)}>
            {running === kind ? <><LoaderCircle size={14} aria-hidden className="animate-spin motion-reduce:animate-none" />修复中</> : label}
          </button>
        </div>)}
      {(missing > 0 || uncollected > 0) && !selection && !symbol && <div className="flex items-center gap-3 py-4">
        <Wallet size={18} aria-hidden className="shrink-0 text-ink-2 max-sm:hidden" />
        <div className="min-w-0 flex-1">
          <h3 className="flex flex-wrap items-baseline gap-x-2 font-medium">账户资产
            {missing > 0 && <span className="text-xs font-normal text-warn">缺失 {missing} 次</span>}
            {uncollected > 0 && <span className="text-xs font-normal text-ink-2">未采集 {uncollected} 次</span>}
          </h3>
          <p className="mt-1 text-xs leading-5 text-ink-2">{uncollected > 0 && '执行前失败，未采集当时的资产。'}{missing > 0 ? '缺失快照无法仅靠流水还原。' : '有当时的余额记录时可手工补录。'}</p>
        </div>
        <button className="h-9 w-24 shrink-0 rounded-lg text-ink-2 enabled:hover:bg-fill disabled:opacity-50" disabled={!!running} onClick={() => onManual(true)}>{missing ? '核对资产' : '查看记录'}</button>
      </div>}
    </div>
    <TargetReviews chart={chart} symbol={symbol} selection={selection} />
    {error != null && <div className="px-5 pb-3"><ErrorNotice title="修复失败" intent="mutation" error={error} /></div>}
    <footer className="flex flex-wrap items-center justify-between gap-1 border-t border-line px-5 py-2.5 text-xs text-ink-2">
      {running ? <div className="min-w-40 flex-1 space-y-1.5 pr-3">
        <div role="status" className="flex flex-wrap justify-between gap-x-2 tabular-nums">
          <span>{status}</span>
          {counts && <span>{counts.done.toLocaleString()} / {counts.total.toLocaleString()} {{ quotes: '条分钟行情', trades: '笔委托', income: '天' }[running]}</span>}
        </div>
        <StatementProgress label={status} {...(counts?.done ? counts : undefined)} />
      </div> : <span role="status" className="tabular-nums">{pendingEdits ? '请先保存或取消手工修改，再使用快捷修复' : status || '出入金需手工确认，已有修正可撤销'}</span>}
      <button type="button" disabled={!!running} className="ml-auto inline-flex min-h-8 shrink-0 items-center gap-1 rounded-lg px-2 text-accent enabled:hover:bg-fill disabled:opacity-50" onClick={() => onManual()}>手工修复<ChevronRight size={14} aria-hidden /></button>
    </footer>
  </section>
}
