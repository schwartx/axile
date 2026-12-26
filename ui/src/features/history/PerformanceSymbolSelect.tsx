import { useMemo, useState } from 'react'
import { Select } from '@/components/ui/Select'
import { OverflowText } from '@/components/ui/OverflowText'
import { displayCurrencyUnit } from '@/lib/format'
import { amount, lossClass } from '@/features/history/costs'
import type { CostView } from '@/features/history/localAnalysis'

const columns = 'grid grid-cols-[minmax(0,1fr)_12ch_12ch] items-center gap-x-2 text-xs leading-4 tabular-nums'
type SymbolRow = CostView['rows'][number]

function needsTwoLines(group: SymbolRow['buy']) {
  const bp = Math.abs(group?.lossBp ?? 0)
  return (bp > 0 && bp < 0.01) || bp >= 100 || (group?.count ?? 0) >= 100
}

export function PerformanceSymbolSelect({ result, scope, symbols, symbol, busy, onChange }: {
  result: CostView | null; scope: string; symbols: string[]; symbol: string; busy: boolean; onChange: (value: string) => void
}) {
  const [previous, setPrevious] = useState({ scope, result })
  if (scope !== previous.scope || (result && previous.result !== result)) setPrevious({ scope, result })
  const view = result ?? (scope === previous.scope ? previous.result : null)
  const { options, stacked } = useMemo(() => {
    const rows = new Map(view?.rows.map(row => [row.symbol, row]))
    const stacked = !!view?.rows.some(row => needsTwoLines(row.buy) || needsTwoLines(row.sell))
    const options = [{ value: '', label: '全部品种' }, ...symbols.map(name => ({
      value: name, label: name,
      content: <SymbolOption name={name} row={rows.get(name)} loaded={!!view} stacked={stacked} />,
    }))]
    return { options, stacked }
  }, [symbols, view])
  return <Select ariaLabel="绩效图品种" searchable uniformRows={stacked ? 'double' : 'single'} floatingTitle="品种列表" menuWidth={402} appearance="inline" busy={busy}
    className="min-h-7! w-20 gap-1 px-1 text-xs @min-[21rem]:w-28 @min-[21rem]:px-2 @min-[1100px]:w-36" value={symbol} selectedValue={<OverflowText text={symbol || '全部品种'} />} onChange={onChange}
    menuHeader={<div className={`${columns} ml-[34px] mr-[14px] border-b border-line py-1 text-ink-2`}>
      <span>品种</span><span className="text-right">买入滑点 BP</span><span className="text-right">卖出滑点 BP</span>
    </div>}
    options={options} />
}

function SymbolOption({ name, row, loaded, stacked }: {
  name: string; row?: SymbolRow; loaded: boolean; stacked: boolean
}) {
  return <span className={columns}>
    <span className="truncate" title={name}>{name}</span>
    {(['buy', 'sell'] as const).map(side => {
      const group = row?.[side]
      const bp = group?.lossBp
      const loss = `${bp != null && bp > 0 ? '+' : ''}${amount(bp ?? null)}`
      return <span key={side} className={`grid text-right ${stacked ? 'grid-cols-1' : 'grid-cols-[minmax(0,1fr)_5ch] gap-x-1'}`}>
        <OverflowText className={lossClass(bp)} text={loss} />
        <OverflowText className="text-ink-2" text={loaded ? `${group?.count ?? 0} 笔` : '—'} />
      </span>
    })}
  </span>
}

export function SymbolSideSelect({ result, symbol, side, onChange }: {
  result: CostView | null; symbol: string; side: string; onChange: (side: string) => void
}) {
  const row = result?.rows.find(row => row.symbol === symbol)
  return (
    <div role="group" aria-label="成交方向" className="flex flex-wrap justify-end gap-x-2 gap-y-1 text-sm text-ink-3">
      {[['', '全部方向'], ['buy', '买入'], ['sell', '卖出'], ...(row?.hasUnknownSide || side === 'none' ? [['none', '未知']] : [])].map(([value, label]) =>
        <button key={value} type="button" aria-pressed={side === value} onClick={() => onChange(value)} className={`min-h-7 whitespace-nowrap border-b ${side === value ? 'border-current font-medium text-ink-1' : 'border-transparent hover:text-ink-1'}`}>{label}</button>)}
    </div>
  )
}

export function SymbolSlippage({ result, symbol, side, currency }: {
  result: CostView | null; symbol: string; side: string; currency?: string | null
}) {
  const summary = result?.detail?.symbol === symbol && result.detail.side === side ? result.detail.result.summary : null
  const coverage = !summary ? '—' : summary.coverage == null ? `${summary.covered}/${summary.count} 笔` : `${amount(summary.coverage * 100)}%（成交额）`
  return (
    <section aria-label={`${symbol}成交滑点摘要`} className="flex min-h-7 min-w-0 max-w-full flex-wrap items-center gap-x-4 gap-y-1 text-sm text-ink-3 tabular-nums">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 [&>span]:whitespace-nowrap">
        <span>{summary ? `${summary.count} 笔成交` : '成交 —'}</span>
        <span>滑点损耗 <span className={lossClass(summary?.lossBp)}>{amount(summary?.lossBp ?? null)} BP</span></span>
        <span>滑点成本 <span className={lossClass(summary?.cost)}>{amount(summary?.cost ?? null)} {displayCurrencyUnit(currency)}</span></span>
        <span>参考价覆盖 {coverage}</span>
      </div>
    </section>
  )
}
