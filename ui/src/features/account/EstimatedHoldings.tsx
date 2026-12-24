import { NumberTicker } from '@/components/ui/NumberTicker'
import { holdingPnl, type Estimate, type EstimatedPosition } from '@/features/account/equityStream'
import { sameHoldingSymbol } from '@/features/account/holdingDetailModel'
import { positionDecimalText, positionNumber, valuationLabel } from '@/features/account/positionRecordsModel'
import { returnColor } from '@/features/history/performance'
import { displayCurrencyUnit } from '@/lib/format'
import { formatObservedAt } from '@/lib/scheduleTime'

function totalPnl(rows: EstimatedPosition[]) {
  let total = 0
  for (const row of rows) {
    const value = holdingPnl(row)
    if (value == null) return null
    total += value
  }
  return total
}

export function EstimatePnl({ value }: { value: number | null | undefined }) {
  const pnl = positionNumber(value)
  if (pnl == null) return <>—</>
  return <NumberTicker
    className={`[--number-flow-mask-height:0.08em] ${returnColor(pnl)}`}
    value={pnl}
    prefix={pnl > 0 ? '+' : undefined}
    format={{ minimumFractionDigits: 2, maximumFractionDigits: 2 }}
  />
}

export function Exposure({ estimate }: { estimate: Estimate }) {
  if (estimate.equity == null || estimate.equity <= 0) return null
  let gross = 0
  let net = 0
  for (const pos of estimate.positions) {
    if (pos.market_value == null) return null
    gross += pos.market_value
    net += pos.direction === '多头' ? pos.market_value : -pos.market_value
  }
  return <span className="num text-xs text-ink-2">
    估算杠杆 {(gross / estimate.equity).toFixed(2)}× · 净敞口 {(100 * net / estimate.equity).toFixed(1)}%
  </span>
}

export function EstimatedHoldings({ estimate, symbol, currency }: { estimate: Estimate | null; symbol?: string; currency: string }) {
  const mark = estimate?.price_basis === 'mark'
  const shares = estimate?.price_basis === 'last'
  const pnlLabel = !estimate ? '持仓盈亏' : mark || shares ? '浮动盈亏' : '当日持仓盈亏'
  const positions = estimate?.positions ?? []
  const rows = symbol ? positions.filter(pos => sameHoldingSymbol(pos.symbol, symbol)) : positions
  if (estimate && !rows.length) return <p className="my-3 text-xs text-ink-3">
    {estimate.projected && '按账户回报估算 · '}{symbol ? '该合约已无持仓' : '当前空仓'}
  </p>
  return <section className="my-3 min-w-0" aria-label="持仓实时估值">
    {estimate && <div className="mb-1 flex flex-wrap items-baseline gap-x-4 gap-y-1 text-xs text-ink-3">
      {!symbol && <><span className="num text-sm text-ink-1">估算权益 {positionDecimalText(estimate.equity)} {displayCurrencyUnit(currency)}</span>
        <Exposure estimate={estimate} /></>}
      <span>权益基准 · {formatObservedAt(estimate.observed_at, Date.now(), 'second')}</span>
      <span>{pnlLabel}合计 <EstimatePnl value={totalPnl(rows)} /></span>
    </div>}
    <div className="overflow-x-auto">
      <table className="num w-full whitespace-nowrap text-right text-[13px] [&_th]:font-medium [&_td]:py-1.5 [&_th]:py-1.5 [&_td+td]:pl-4 [&_th+th]:pl-4">
        <thead className="text-xs text-ink-3"><tr>
          {!symbol && <th className="text-left">{shares ? '证券' : '合约'}</th>}<th>持仓</th><th>{!estimate ? '价格' : mark ? '标记价格' : rows.some(pos => valuationLabel(pos)) ? '估值价格' : '最新价'}</th><th>{shares ? '市值' : '货值'}</th><th>仓位</th><th>{pnlLabel}</th>{!mark && <th>查询后收益贡献</th>}
        </tr></thead>
        <tbody>{!estimate ? <tr className="border-t border-line text-ink-3">
          <td colSpan={symbol ? 6 : 7} className="text-center">等待实时估值</td>
        </tr> : rows.map(pos => {
          const long = pos.direction === '多头'
          const signed = pos.market_value == null ? null : long ? pos.market_value : -pos.market_value
          return <tr key={pos.symbol + pos.direction} className="border-t border-line">
            {!symbol && <td className="text-left">{pos.symbol}</td>}
            <td className={long ? 'text-up' : 'text-down'}>{long ? '多' : '空'} {pos.volume}{shares ? ' 股' : !mark && ' 手'}</td>
            <td title={pos.quote_time ? formatObservedAt(pos.quote_time, Date.now(), 'second') : undefined}>{pos.price ?? '—'}{pos.closed && <span className="ml-1 text-xs text-ink-3">{valuationLabel(pos) ?? '休市'}</span>}</td>
            <td>{positionDecimalText(pos.market_value)}</td>
            <td>{signed != null && estimate.equity != null && estimate.equity > 0 ? (100 * signed / estimate.equity).toFixed(2) + '%' : '—'}</td>
            <td><EstimatePnl value={holdingPnl(pos)} /></td>
            {!mark && <td className={pos.pnl == null ? undefined : returnColor(pos.pnl)}>{pos.pnl != null && estimate.base > 0 ? (100 * pos.pnl / estimate.base).toFixed(3) + '%' : '—'}</td>}
          </tr>
        })}</tbody>
      </table>
    </div>
  </section>
}
