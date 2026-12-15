import type { Estimate } from '@/features/account/equityStream'
import { sameHoldingSymbol } from '@/features/account/holdingDetailModel'
import { positionDecimalText } from '@/features/account/positionRecordsModel'
import { returnColor } from '@/features/history/performance'
import { displayCurrencyUnit } from '@/lib/format'
import { formatObservedAt } from '@/lib/scheduleTime'

export function EstimatePnl({ value }: { value: number }) {
  return <span className={returnColor(value)}>{value > 0 ? '+' : ''}{positionDecimalText(value)}</span>
}

export function Exposure({ estimate }: { estimate: Estimate }) {
  if (estimate.equity <= 0) return null
  let gross = 0
  let net = 0
  for (const pos of estimate.positions) {
    gross += pos.market_value
    net += pos.direction === '多头' ? pos.market_value : -pos.market_value
  }
  return <span className="num text-xs text-ink-2">
    估算杠杆 {(gross / estimate.equity).toFixed(2)}× · 净敞口 {(100 * net / estimate.equity).toFixed(1)}%
  </span>
}

export function EstimatedHoldings({ estimate, symbol, currency }: { estimate: Estimate; symbol?: string; currency: string }) {
  const rows = symbol ? estimate.positions.filter(pos => sameHoldingSymbol(pos.symbol, symbol)) : estimate.positions
  if (!rows.length) return null
  return <section className="my-3 min-w-0" aria-label="持仓实时估值">
    <div className="mb-1 flex flex-wrap items-baseline gap-x-4 gap-y-1 text-xs text-ink-3">
      {!symbol && <><span className="num text-sm text-ink-1">估算权益 {positionDecimalText(estimate.equity)} {displayCurrencyUnit(currency)}</span>
        <Exposure estimate={estimate} /></>}
      <span>估值基准 · {formatObservedAt(estimate.observed_at, Date.now(), 'second')}</span>
      <span>合计盈亏变化 <EstimatePnl value={rows.reduce((sum, row) => sum + row.pnl, 0)} /></span>
    </div>
    <div className="overflow-x-auto">
      <table className="num w-full whitespace-nowrap text-right text-[13px] [&_th]:font-medium [&_td]:py-1.5 [&_th]:py-1.5 [&_td+td]:pl-4 [&_th+th]:pl-4">
        <thead className="text-xs text-ink-3"><tr>
          {!symbol && <th className="text-left">合约</th>}<th>持仓</th><th>最新价</th><th>货值</th><th>仓位</th><th>盈亏变化</th><th>收益贡献</th>
        </tr></thead>
        <tbody>{rows.map(pos => {
          const long = pos.direction === '多头'
          const signed = long ? pos.market_value : -pos.market_value
          return <tr key={pos.symbol + pos.direction} className="border-t border-line">
            {!symbol && <td className="text-left">{pos.symbol}</td>}
            <td className={long ? 'text-up' : 'text-down'}>{long ? '多' : '空'} {pos.volume} 手</td>
            <td title={formatObservedAt(pos.quote_time, Date.now(), 'second')}>{pos.price}</td>
            <td>{positionDecimalText(pos.market_value)}</td>
            <td>{estimate.equity > 0 ? (100 * signed / estimate.equity).toFixed(2) + '%' : '—'}</td>
            <td><EstimatePnl value={pos.pnl} /></td>
            <td className={returnColor(pos.pnl)}>{estimate.base > 0 ? (100 * pos.pnl / estimate.base).toFixed(3) + '%' : '—'}</td>
          </tr>
        })}</tbody>
      </table>
    </div>
  </section>
}
