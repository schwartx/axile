import { ChevronRight } from 'lucide-react'
import type { ContractDraft, SignalDraft } from './signalData'

export function ContractList({ rows, defaults, edit }: {
  rows: ContractDraft[]
  defaults: SignalDraft
  edit?: (row: ContractDraft) => void
}) {
  const grid = 'grid w-full grid-cols-[minmax(0,2fr)_minmax(5rem,1fr)_minmax(4rem,1fr)_minmax(5rem,1fr)_minmax(4rem,1fr)_1rem] items-center gap-2 px-2 text-right'
  return <div className="@container border-b border-line">
    <div className={grid + ' border-y border-line py-2 text-xs text-ink-3 @max-[32rem]:hidden'}>
      <span className="text-left">合约</span><span>保证金模式</span><span>杠杆</span><span>手续费</span><span>档位</span>
    </div>
    {rows.map(row => {
      const { symbol, override } = row
      const isolated = override?.isolated ?? (defaults.followMarginMode === 'isolated')
      const body = <>
        <span className="truncate text-left font-medium @max-[32rem]:col-span-4" title={symbol}>
          {symbol === '*' ? '通用档位（*）' : symbol}
          {!override && <span className="ml-2 text-xs font-normal text-ink-3">默认</span>}
        </span>
        <span className="@max-[32rem]:col-start-1">{isolated ? '逐仓' : '全仓'}</span>
        <span>{override?.leverage ?? defaults.followLeverage}×</span>
        <span>{override?.fee_bps ?? defaults.followFeeBps} bp</span>
        <span>{row.tiers.length} 档</span>
        {edit && <ChevronRight size={15} aria-hidden className="text-ink-3 @max-[32rem]:col-start-5 @max-[32rem]:row-start-1" />}
      </>
      const style = grid + ' border-b border-line py-3 text-[13px] tabular-nums last:border-0 @max-[32rem]:grid-cols-[auto_auto_auto_1fr_1rem] @max-[32rem]:text-left'
      return edit ? <button key={symbol} type="button" className={style + ' cursor-pointer hover:bg-fill focus-visible:outline-accent'}
        onClick={() => edit(row)}>{body}</button> : <div key={symbol} className={style}>{body}</div>
    })}
  </div>
}
