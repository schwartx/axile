import { referencePriceLabel } from '@/features/account/positionRecordsModel'
import { memo, useMemo } from 'react'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { holdingPnl, holdingWeightPercent, type Estimate, type EstimatedPosition } from '@/features/account/equityStream'
import { sameHoldingSymbol } from '@/features/account/holdingDetailModel'
import { positionDecimalText, positionNumber } from '@/features/account/positionRecordsModel'
import { returnColor } from '@/features/history/performance'
import { displayCurrencyUnit } from '@/lib/format'
import { formatBeijingDate, formatObservedAt } from '@/lib/scheduleTime'

function totalPnl(rows: EstimatedPosition[]) {
  let total = 0
  for (const row of rows) {
    const value = holdingPnl(row)
    if (value == null) return null
    total += value
  }
  return total
}

export const EstimatePnl = memo(function EstimatePnl({ value, animate = false }: { value: number | null | undefined; animate?: boolean }) {
  const pnl = positionNumber(value)
  if (pnl == null) return <>—</>
  // 明细逐格滚动会反复测量整张表，只让合计读数滚动。
  if (!animate) return <span className={returnColor(pnl)}>{pnl > 0 ? '+' : ''}{positionDecimalText(pnl)}</span>
  return <NumberTicker
    className={`[--number-flow-mask-height:0.08em] ${returnColor(pnl)}`}
    value={pnl}
    prefix={pnl > 0 ? '+' : undefined}
    format={{ minimumFractionDigits: 2, maximumFractionDigits: 2 }}
  />
})

export function Exposure({ estimate }: { estimate: Pick<Estimate, 'equity' | 'positions'> }) {
  if (estimate.equity == null || estimate.equity <= 0) return null
  let gross = 0
  let net = 0
  for (const pos of estimate.positions) {
    if (pos.marketValue == null) return null
    gross += pos.marketValue
    net += pos.direction === '多头' ? pos.marketValue : -pos.marketValue
  }
  return <span className="num text-xs text-ink-2">
    估算杠杆 {(gross / estimate.equity).toFixed(2)}× · 净敞口 {(100 * net / estimate.equity).toFixed(1)}%
  </span>
}

const HoldingRow = memo(function HoldingRow({ pos, showSymbol, basis, base, today, weight }: {
  pos: EstimatedPosition
  showSymbol: boolean
  basis: Estimate['priceBasis']
  base: number
  today: number
  weight: string
}) {
  const long = pos.direction === '多头'
  const mark = basis === 'mark'
  const shares = basis === 'last'
  return <tr className="border-t border-line">
    {showSymbol && <td className="text-left">{pos.symbol}</td>}
    <td className={long ? 'text-up' : 'text-down'}>{long ? '多' : '空'} {pos.volume}{shares ? ' 股' : !mark && ' 手'}</td>
    <td title={pos.quoteTime ? formatObservedAt(pos.quoteTime, today, 'second') : undefined}>{pos.price ?? '—'}{pos.closed && <span className="ml-1 text-xs text-ink-3">{referencePriceLabel(pos.valuationSource) ?? '休市'}</span>}</td>
    <td>{positionDecimalText(pos.marketValue)}</td>
    <td>{weight}</td>
    <td><EstimatePnl value={holdingPnl(pos)} /></td>
    {!mark && <td className={pos.pnl == null ? undefined : returnColor(pos.pnl)}>{pos.pnl != null && base > 0 ? (100 * pos.pnl / base).toFixed(3) + '%' : '—'}</td>}
  </tr>
})

export function EstimatedHoldings({ estimate, symbol, currency }: { estimate: Estimate | null; symbol?: string; currency: string }) {
  const mark = estimate?.priceBasis === 'mark'
  const shares = estimate?.priceBasis === 'last'
  const pnlLabel = !estimate ? '持仓盈亏' : mark || shares ? '浮动盈亏' : '当日持仓盈亏'
  const positions = estimate?.positions
  const rows = useMemo(() => symbol ? positions?.filter(pos => sameHoldingSymbol(pos.symbol, symbol)) ?? [] : positions ?? [], [positions, symbol])
  const pnl = useMemo(() => totalPnl(rows), [rows])
  // 相对时间提示只在北京时间换日时需要为所有行刷新。
  const today = Date.parse(formatBeijingDate(new Date().toISOString()))
  if (estimate && !rows.length) return estimate.projected ? <p className="my-3 text-xs text-ink-3">按账户回报估算 · {symbol ? '该合约已无持仓' : '当前空仓'}</p> : null
  return <section className="my-3 min-w-0" aria-label="持仓实时估值">
    {estimate && <div className="mb-1 flex flex-wrap items-baseline gap-x-4 gap-y-1 text-xs text-ink-3">
      {!symbol && <><span className="num text-sm text-ink-1">估算权益 {positionDecimalText(estimate.equity)} {displayCurrencyUnit(currency)}</span>
        <Exposure estimate={estimate} /></>}
      <span>权益基准 · {formatObservedAt(estimate.observedAt, Date.now(), 'second')}</span>
      <span>{pnlLabel}合计 <EstimatePnl animate value={pnl} /></span>
    </div>}
    <div className="overflow-x-auto">
      <table className="num w-full whitespace-nowrap text-right text-[13px] [&_th]:font-medium [&_td]:py-1.5 [&_th]:py-1.5 [&_td+td]:pl-4 [&_th+th]:pl-4">
        <thead className="text-xs text-ink-3"><tr>
          {!symbol && <th className="text-left">{shares ? '证券' : '合约'}</th>}<th>持仓</th><th>{!estimate ? '价格' : mark ? '标记价格' : '最新价'}</th><th>{shares ? '市值' : '货值'}</th><th>仓位</th><th>{pnlLabel}</th>{!mark && <th>查询后收益贡献</th>}
        </tr></thead>
        <tbody>{!estimate ? <tr className="border-t border-line text-ink-3">
          <td colSpan={symbol ? 6 : 7} className="text-center">等待实时估值</td>
        </tr> : rows.map(pos => {
          // 权益是所有行的分母。每帧重新计算显示值，舍入后相同的行可复用。
          const percent = holdingWeightPercent(pos, estimate.equity)
          const weight = percent == null ? '—' : percent.toFixed(2) + '%'
          return <HoldingRow key={pos.symbol + pos.direction} pos={pos} showSymbol={!symbol}
            basis={estimate.priceBasis} base={estimate.base} today={today} weight={weight} />
        })}</tbody>
      </table>
    </div>
  </section>
}
