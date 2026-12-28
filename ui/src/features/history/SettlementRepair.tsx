import { Check, Download, Info, Minus, Square } from 'lucide-react'
import { StatementProgress } from '@/components/ui/StatementProgress'
import { DatePicker } from '@/components/ui/DatePicker'
import { Tooltip } from '@/components/ui/Tooltip'
import type { SettlementItem } from '@/lib/api/performance'
import { quantityText } from './costs'
import { tradeAction } from './externalTrades'
import type { useSettlementRepair } from './useSettlementRepair'

type Repair = ReturnType<typeof useSettlementRepair>

export function TradeCheck({ checked, label, disabled, toggle }: {
  checked: boolean | 'mixed'; label: string; disabled: boolean; toggle: () => void
}) {
  const Icon = checked === 'mixed' ? Minus : Check
  return <button type="button" role="checkbox" aria-checked={checked} aria-label={label} disabled={disabled}
    className="grid size-8 place-items-center rounded-md hover:bg-fill focus-visible:outline-accent disabled:opacity-45" onClick={toggle}>
    <span aria-hidden className={`grid size-4 place-items-center rounded-[3px] border ${checked ? 'border-accent bg-accent-soft text-accent' : 'border-ink-3'}`}>
      {checked && <Icon size={12} strokeWidth={2.5} />}
    </span>
  </button>
}

export function StatementToolbar({ repair, disabled }: { repair: Repair; disabled: boolean }) {
  const { ready, day, total, dates, available, complete, running, pending, progress: { done, missing, skipped, conflicts, excluded }, error } = repair
  const started = running || pending || done > 0 || !!error
  const label = complete ? '核对完成' : pending ? running ? '正在获取' : '正在停止' : !repair.canQuery ? '等待连接' : running ? '正在获取' : '已暂停'
  return <section className="mt-auto space-y-2.5 border-t border-line px-1 pt-3 text-xs text-ink-2">
    <div className="flex items-center gap-1 font-medium text-ink-1">{repair.income ? '核对损益流水' : '从结算单获取'}
      <Tooltip arrow content={repair.income ? '按上海时间核对已结束的自然日。只显示绩效区间内的流水，不含起点，含截止时刻。优先读取本地归档和已采用的修正。仅有本地修正时仍可撤销。连接账户后可勾选「重新获取可查日期」更新归档。勾选流水并保存后生效。' : '优先读本地，离线只核对已下载日期。勾选核对结果后，点击「保存并重算」生效。'}>
        <button type="button" aria-label="结算单获取说明" className="grid size-6 place-items-center rounded-md text-ink-3 hover:bg-fill"><Info size={14} /></button>
      </Tooltip>
    </div>
    {available.length > 0 && <div role="group" aria-label="结算单查询区间" className="grid grid-cols-[auto_1fr] items-center gap-2">
      <span>开始</span>
      <DatePicker ariaLabel="结算单开始日期" value={dates.from} max={dates.to} availableDays={available}
        disabled={disabled || started} onChange={from => repair.setDates({ ...dates, from })} />
      <span>结束</span>
      <DatePicker ariaLabel="结算单结束日期" value={dates.to} min={dates.from} availableDays={available}
        disabled={disabled || started} onChange={to => repair.setDates({ ...dates, to })} />
    </div>}
    {repair.income && ready && !started && repair.localCount > 0 && <label className="-ml-2 flex min-h-8 cursor-pointer items-center">
      <TradeCheck label="重新获取可查日期" disabled={disabled} checked={repair.refresh} toggle={() => repair.setRefresh(!repair.refresh)} />
      重新获取可查日期
    </label>}
    <div role="status" className="flex justify-between tabular-nums">
      {started ? <><span>{label}</span><span>{done} / {total}</span></> : repair.rangeCount ? `本地 ${repair.localCount} / ${repair.rangeCount} 天` : '无可用交易日'}
    </div>
    {!ready && !started && repair.rangeCount > repair.localCount && <p className="text-ink-3">离线仅核对本地，连接后可补齐。</p>}
    {started && <>
      <StatementProgress label="结算单倒查进度" done={done} total={total} />
      <div className="space-y-1 leading-5">
        {!complete && <p>{day}</p>}
        <p>已获取 {done - missing - skipped} 天 · 无单 {missing} 天</p>
        {skipped > 0 && <p className="text-warn">已跳过 {skipped} 天</p>}
        {excluded > 0 && <p>已排除区间外 {excluded} 笔</p>}
        {conflicts > 0 && <p className="text-warn">{conflicts} 笔{repair.income ? '需核对' : '无法匹配'}</p>}
      </div>
    </>}
    {error && <p role="alert" className="break-words text-warn">{error}
      <button type="button" className="ml-1 min-h-7 text-accent hover:underline disabled:opacity-45" disabled={disabled} onClick={repair.skip}>跳过当天</button>
    </p>}
    {(!complete || !started) && <button type="button" disabled={disabled || !total || (!running && (!repair.canQuery || pending))}
      onClick={running ? repair.stop : repair.start}
      className="flex min-h-8 w-full items-center justify-center gap-1.5 rounded-lg border border-line bg-surface font-medium text-accent hover:bg-fill focus-visible:outline-accent disabled:opacity-45">
      {running ? <Square size={12} /> : <Download size={14} />}{running ? '停止' : error ? '重试' : started ? '继续查询' : '开始获取'}
    </button>}
  </section>
}

export function StatementItems({ items, repair, saving }: { items: SettlementItem[]; repair: Repair; saving: boolean }) {
  const checked = new Set(repair.checked)
  const n = items.filter(i => checked.has(i.id)).length
  const assets = items[0].kind === 'asset'
  return <table aria-label="结算单待核对" className="w-full text-left">
    <thead><tr>
      <th className="w-10"><TradeCheck label="全选当前核对项" checked={!n ? false : n === items.length ? true : 'mixed'}
        disabled={saving} toggle={() => repair.toggle(items, n !== items.length)} /></th>
      <th>交易日</th>
      {!assets && <><th>合约</th><th>方向</th><th className="text-right">手数</th><th className="text-right">成交价</th><th>成交编号</th></>}
      <th className="text-right">上次结算值</th><th className="text-right">{assets ? '日终权益' : '逐笔手续费'}（元）</th><th className="text-right">差值</th>
    </tr></thead>
    <tbody>{items.map(item => <tr key={item.id}>
      <td><TradeCheck label={`采用 ${item.day} ${item.key}`} checked={checked.has(item.id)} disabled={saving}
        toggle={() => repair.toggle([item], !checked.has(item.id))} /></td>
      <td>{item.day}</td>
      {!assets && <><td className="font-medium">{item.key.split(':')[2]}</td>
        <td>{tradeAction({ direction: item.direction === '0' ? 'BUY' : 'SELL', offset: item.offset })}</td>
        <td className="text-right">{item.volume}</td><td className="text-right">{item.price}</td>
        <td className="text-ink-2">{item.key.split(':').at(-1)}</td></>}
      <td className="text-right text-ink-2">{quantityText(item.previous)}</td>
      <td className="text-right font-medium">{quantityText(item.amount)}</td>
      <td className="text-right">{quantityText(item.previous == null ? null : item.amount - item.previous)}</td>
    </tr>)}</tbody>
  </table>
}
