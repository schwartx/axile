import { ArrowLeftRight, ChartCandlestick, ChevronRight, LoaderCircle, ReceiptText, Wallet } from 'lucide-react'
import { useState } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { getPerformanceRepairs, previewStatement, repairHistory, savePerformanceRepairs, type AnalysisChart, type StatementScope } from '@/lib/api/performance'
import type { ChannelCapability } from '@/types/api'
import { inSelection, selectionLabel, type ChartSelection } from './chartModel'

type Kind = NonNullable<ChannelCapability['history_repair']>[number]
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

async function repairIncome({ accountId, chart, signal, selection, symbol, setSaving, manualScope }: Props, progress: (label: string) => void) {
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
    progress(`核对流水 · ${index + 1} / ${days.length} 天`)
    if (!local.has(day)) {
      if (remote) await new Promise(resolve => window.setTimeout(resolve, 1000))
      remote = true
    }
    signal.throwIfAborted()
    const result = await previewStatement(accountId, chart, preview, day, signal, false, true)
    for (const item of result.income ?? []) {
      if ((symbol && item.symbol !== symbol) || !inSelection(selection, Date.parse(item.occurred_at))) continue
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

export function QuickRepair(props: Props) {
  const { accountId, chart, selection, symbol, actions, signal, pendingEdits, setSaving, onManual, onSaved } = props
  // 快捷保存会切换绩效版本，不能覆盖尚未提交的手工修正。
  const disabled = props.disabled || pendingEdits > 0
  const [running, setRunning] = useState<Kind | null>(null)
  const [status, setStatus] = useState('')
  const [error, setError] = useState<unknown>(null)
  const gaps = chart.quote_gaps?.filter(g => (!symbol || g.symbol === symbol) && inSelection(selection, Date.parse(g.time), g.record_id)) ?? []
  const missing = chart.result.invalid_asset_count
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
    setStatus({ quotes: '正在读取历史行情…', trades: '正在核对委托和成交…', income: '正在读取流水…' }[kind])
    try {
      const ids = !selection ? null : kind === 'quotes' ? gaps.map(g => g.record_id)
        : chart.execution_index.filter(r => inSelection(selection, r.time_ms, r.record_id)).map(r => r.record_id)
      const result = kind === 'income' ? await repairIncome(props, setStatus)
        : await repairHistory(accountId, chart, kind, ids, symbol, signal)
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
      {missing > 0 && !selection && !symbol && <div className="flex items-center gap-3 py-4">
        <Wallet size={18} aria-hidden className="shrink-0 text-ink-2 max-sm:hidden" />
        <div className="min-w-0 flex-1">
          <h3 className="font-medium">账户资产<span className="ml-2 text-xs font-normal text-warn">缺失 {missing} 次</span></h3>
          <p className="mt-1 text-xs leading-5 text-ink-2">缺少当时的资产快照，流水无法还原盘中浮盈。</p>
        </div>
        <button className="h-9 w-24 shrink-0 rounded-lg text-ink-2 enabled:hover:bg-fill disabled:opacity-50" disabled={!!running} onClick={() => onManual(true)}>核对资产</button>
      </div>}
    </div>
    {error != null && <div className="px-5 pb-3"><ErrorNotice title="修复失败" intent="mutation" error={error} /></div>}
    <footer className="flex flex-wrap items-center justify-between gap-1 border-t border-line px-5 py-2.5 text-xs text-ink-2">
      <span role="status" className="tabular-nums">{pendingEdits ? '请先保存或取消手工修改，再使用快捷修复' : status || '出入金需手工确认，已有修正可撤销'}</span>
      <button type="button" disabled={!!running} className="ml-auto inline-flex min-h-8 shrink-0 items-center gap-1 rounded-lg px-2 text-accent enabled:hover:bg-fill disabled:opacity-50" onClick={() => onManual()}>手工修复<ChevronRight size={14} aria-hidden /></button>
    </footer>
  </section>
}
