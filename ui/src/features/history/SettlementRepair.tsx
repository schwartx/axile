import { Download, Square, Check, Minus } from 'lucide-react'
import { DatePicker } from '@/components/ui/DatePicker'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import type { useSettlementRepair } from './useSettlementRepair'
import type { SettlementItem } from '@/lib/api/performance'
import { tradeAction } from './externalTrades'
import { quantityText } from './costs'

export function TradeCheck({ checked }: { checked: boolean | 'mixed' }) {
  const Icon = checked === 'mixed' ? Minus : Check
  return <span aria-hidden className={`inline-flex size-4 shrink-0 items-center justify-center rounded-[3px] border ${checked ? 'border-accent bg-accent-soft text-accent' : 'border-ink-3'}`}>
    {checked && <Icon size={12} strokeWidth={2.5} />}
  </span>
}

type Repair = ReturnType<typeof useSettlementRepair>

export function StatementToolbar({ accountId, repair, disabled }: { accountId: number; repair: Repair; disabled: boolean }) {
  const { days, ready, day, total, dates, available, complete, running, pending, progress: { done, missing, skipped, conflicts }, error } = repair
  const started = running || pending || done > 0 || !!error
  const label = complete ? '核对完成' : pending ? running ? '正在查询' : '正在停止' : !ready ? '等待连接' : running ? '正在查询' : '已暂停'
  return <div className="mb-3 border-b border-line pb-3 text-xs text-ink-2">
    <div className="flex flex-wrap items-center gap-2">
      <fieldset disabled={pending || disabled} className="min-w-0"><AccountConnectionStatus accountId={accountId} /></fieldset>
      {!started && total > 0 && <div role="group" aria-label="结算单查询区间" className="flex items-center gap-1.5">
        <span>起</span>
        <DatePicker ariaLabel="结算单开始日期" value={dates.from} max={dates.to} availableDays={available}
          disabled={disabled} onChange={from => repair.setDates({ ...dates, from })} />
        <span>止</span>
        <DatePicker ariaLabel="结算单结束日期" value={dates.to} min={dates.from} availableDays={available}
          disabled={disabled} onChange={to => repair.setDates({ ...dates, to })} />
      </div>}
      <span role="status" className="tabular-nums">{started ? `${label}${complete ? '' : ' ' + day}` : total ? `${total} 个交易日` : '无可用交易日'}</span>
      {started && <span className="tabular-nums">{done} / {total}</span>}
      {(!complete || !started) && <button type="button" disabled={disabled || !total || (!running && (!ready || pending))}
        onClick={running ? repair.stop : repair.start}
        className="ml-auto inline-flex min-h-8 items-center gap-1.5 rounded-lg border border-line px-3 text-accent hover:bg-fill focus-visible:outline-accent disabled:opacity-45">
        {running ? <Square size={12} /> : <Download size={14} />}{running ? '停止' : error ? '重试' : started ? '继续查询' : '从结算单获取'}
      </button>}
    </div>
    {started && <div role="progressbar" aria-label="结算单倒查进度" aria-valuemin={0} aria-valuemax={total} aria-valuenow={done}
      className="my-2 h-1 overflow-hidden rounded-full bg-fill">
      <div className="h-full rounded-full bg-accent transition-[width] duration-200 motion-reduce:transition-none" style={{ width: `${100 * done / total}%` }} />
    </div>}
    {started ? <p>已获取 {done - missing - skipped} 天 · 无结算单 {missing} 天{skipped > 0 && <span className="text-warn"> · 已跳过 {skipped} 天</span>}{conflicts > 0 && <span className="text-warn"> · {conflicts} 笔无法匹配</span>} · 保存后生效</p>
      : !!total && <p className="mt-1.5">{total === 1 ? `查询 ${days[0]} 的结算单` : `从 ${days[0]} 逐日倒查至 ${days.at(-1)}`}，仅预览当前账户的修复项。</p>}
    {error && <p role="alert" className="mt-1 break-words text-warn">{day} · {error}
      <button type="button" className="ml-2 min-h-7 text-accent hover:underline disabled:opacity-45" disabled={disabled || !ready} onClick={repair.skip}>跳过当天</button>
    </p>}
  </div>
}

export function StatementItems({ items, repair, saving }: { items: SettlementItem[]; repair: Repair; saving: boolean }) {
  const checked = new Set(repair.checked)
  const all = items.every(i => checked.has(i.id))
  const assets = items[0]?.kind === 'asset'
  return <>
    <div className="flex items-center justify-between gap-2 pb-2 text-xs text-ink-2">
      <span>{assets ? '只补日终权益，保留盘中资产快照。' : items[0]?.kind === 'trade' ? '仅按交易日补录，含手续费，不生成盘中成交点。' : '按成交编号核对，已手工修正的费用仍优先。'}</span>
      <button className="min-h-7 shrink-0 text-accent" disabled={saving} onClick={() => repair.toggle(items, !all)}>{all ? '取消全选' : '全选'}</button>
    </div>
    <div className="quiet-scrollbar min-h-0 flex-1 overflow-auto border-t border-line text-xs tabular-nums">
      {items.map(item => <button key={item.id} role="checkbox" aria-checked={checked.has(item.id)} disabled={saving}
        className="flex min-h-11 w-full items-center gap-3 border-b border-line px-1 text-left hover:bg-fill focus-visible:outline-accent"
        onClick={() => repair.toggle([item], !checked.has(item.id))}>
        <TradeCheck checked={checked.has(item.id)} />
        <span className="text-ink-2">{item.day}</span>
        {assets ? <span>日终权益</span> : <>
          <span>{item.key.split(':')[2]} {tradeAction({ direction: item.direction === '0' ? 'BUY' : 'SELL', offset: item.offset })}</span>
          <span className="text-ink-2">{item.volume} 手 × {item.price}</span>
          <span className="text-ink-3">#{item.key.split(':').at(-1)}</span>
        </>}
        <span className="ml-auto text-right">{item.previous != null && <span className="text-ink-3">{quantityText(item.previous)} → </span>}{!assets && '手续费 '}{quantityText(item.amount)} 元</span>
      </button>)}
    </div>
  </>
}
