import { Fragment, useMemo, useRef, useState } from 'react'
import { Check, ChevronRight, Info } from 'lucide-react'
import { EdgeScrollHints } from '@/components/ui/EdgeScrollHint'
import { Tooltip } from '@/components/ui/Tooltip'
import { displayCurrencyUnit } from '@/lib/format'
import type { AnalysisChart } from '@/lib/api/performance'
import type { ChartSelection } from '@/features/history/chartModel'
import { contributionView } from '@/features/history/contributions'
import type { TimeScaleMode } from '@/features/history/timeScale'
import { ContributionChart } from '@/features/history/ContributionChart'
import { seriesStyle } from '@/components/viz/seriesStyle'
import { amount } from '@/features/history/costs'
import { returnColor } from '@/features/history/performance'
import { OverflowText } from '@/components/ui/OverflowText'

export function ContributionPanel({ chart, selection, scaleMode }: {
  chart: AnalysisChart; selection: ChartSelection; scaleMode: TimeScaleMode
}) {
  const contributionsRef = useRef<HTMLDivElement>(null)
  const view = useMemo(() => contributionView(chart, selection), [chart, selection])
  const [chosen, setChosen] = useState<string[] | null>(null)
  const [expanded, setExpanded] = useState<string | null>(null)
  if (!view) return null
  const { groups, points } = view
  const defaults = groups.filter(r => r.values.some(v => v != null))
  const selected = chosen ?? [...new Set([defaults[0]?.symbol, defaults.at(-1)?.symbol].filter((s): s is string => !!s))]
  const visible = groups.filter(row => selected.includes(row.symbol))
  const toggle = (symbol: string) => setChosen(selected.includes(symbol) ? selected.filter(s => s !== symbol) : [...selected, symbol])
  const incomplete = groups.some(row => row.gross == null)
  return <section className="border-t border-line py-3 [&_button]:min-h-[30px]!" aria-label="品种贡献">
    <div className="mb-2 flex flex-wrap items-center gap-x-2 gap-y-1">
      <h2 className="text-sm font-medium">品种贡献</h2>
      <span className="text-xs text-ink-3">{displayCurrencyUnit(view.currency) || '按原币种'}</span>
      <Tooltip content={<div className="space-y-1 text-xs">
        <p>期初权益 {amount(points[0].account_equity ?? null)} · 期末权益 {amount(points.at(-1)!.account_equity ?? null)}</p>
        <p>毛盈亏含已平仓与持仓浮盈亏，净盈亏仅在费用完整时显示。</p>
        {view.income && <p>已采用的资金费和返佣按收支符号计入净盈亏。无合约的收支只计入账户汇总。</p>}
        <p>盈亏已扣除已录入的净入金；差额包含未获取费用、未录入资金变动及缺失数据，不重复扣除滑点。</p>
        <p>异常处断开，从可靠持仓快照重新归零计算本段盈亏；各段不拼接为完整区间盈亏。</p>
        <p>圆点表示缺口后的新基准，后续显示本段盈亏；缺失区间未补齐。</p>
      </div>} arrow>
        <button type="button" aria-label="品种贡献计算说明" className="inline-flex w-[30px] items-center justify-center rounded text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent"><Info size={14} aria-hidden="true" /></button>
      </Tooltip>
      {view.income?.estimated && <span className="text-xs text-ink-3">异币收支按入账前的历史汇率估算</span>}
      {incomplete && <span role="status" className="text-xs text-warn">区间数据不完整</span>}
    </div>
    <dl className="mb-2 flex flex-wrap gap-x-5 gap-y-1 text-xs tabular-nums">
      {[
        ['权益变化', view.accountChange], ['净入金', view.cashFlow], ['投资盈亏', view.investmentPnl], ['已知毛盈亏', view.knownGross],
        ['已知手续费', view.knownFees],
        ...(view.income ? [['资金费', view.income.funding], ['返佣', view.income.rebate]] : []),
        ['未归因差额', view.unexplained],
      ].map(([label, value]) => <div key={String(label)} className="flex items-baseline gap-2"><dt className="text-ink-3">{label}</dt><dd>{amount(value as number | null)}</dd></div>)}
      {groups.some(row => row.feeMissing > 0) && <div className="text-ink-3"><dt className="sr-only">费用状态</dt><dd>手续费未完整</dd></div>}
    </dl>
    {chart.contributions == null ? <p className="text-sm text-ink-3">当前快照尚无品种贡献，请刷新绩效。</p> : groups.length === 0 ? <p className="text-sm text-ink-3">本区间无可归因品种。</p> : <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(22rem,1.2fr)_minmax(0,1.8fr)]">
      <div className="relative min-w-0">
        <div ref={contributionsRef} role="region" aria-label="品种贡献列表" tabIndex={0} className="h-[290px] min-w-0 overflow-auto overscroll-contain pr-2 focus-visible:outline-2 focus-visible:outline-accent">
          <table className="w-full text-left text-xs tabular-nums"><caption className="sr-only">品种贡献排名，按毛盈亏从高到低；包含已清仓合约</caption>
            <thead className="sticky top-0 z-10 bg-bg text-ink-3 [&_th]:whitespace-nowrap"><tr className="border-b border-line"><th className="py-2 font-normal">品种</th><th className="py-2 pr-3 text-right font-normal">毛盈亏</th><th className="py-2 pr-3 text-right font-normal">净盈亏</th><th className="py-2 font-normal">状态</th></tr></thead>
            <tbody>{groups.map(row => <Fragment key={row.symbol}>
              <tr className="border-b border-line hover:bg-bg-subtle focus-within:bg-bg-subtle">
                <td className="py-1 pr-3"><div className="flex items-center gap-1">
                  <label className="flex min-h-[30px] min-w-0 cursor-pointer items-center gap-2">
                    <span className="relative inline-flex shrink-0 items-center justify-center">
                      <input type="checkbox" checked={selected.includes(row.symbol)} onChange={() => toggle(row.symbol)} aria-label={`查看 ${row.product} 贡献曲线`}
                        style={{ color: seriesStyle(row.symbol).color }}
                        className="peer size-4 cursor-pointer appearance-none rounded-[3px] border border-ink-3 bg-transparent checked:border-current checked:bg-current hover:border-current focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent forced-colors:appearance-auto" />
                      <Check size={12} strokeWidth={2.5} aria-hidden="true" className="pointer-events-none absolute text-bg opacity-0 peer-checked:opacity-100 forced-colors:hidden" />
                    </span>
                    <OverflowText text={row.product} />
                  </label>
                  <button type="button" aria-label={`${expanded === row.symbol ? '收起' : '展开'} ${row.product} 合约与数据状态`} aria-expanded={expanded === row.symbol} className="inline-flex shrink-0 items-center gap-0.5 rounded px-1 text-ink-3 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent" onClick={() => setExpanded(expanded === row.symbol ? null : row.symbol)}>
                    <span className="whitespace-nowrap">{row.contracts.length}合约</span><ChevronRight size={12} aria-hidden="true" className={`transition-transform duration-200 motion-reduce:transition-none ${expanded === row.symbol ? 'rotate-90' : ''}`} />
                  </button>
                </div></td>
                <td className={`whitespace-nowrap py-1 pr-3 text-right ${returnColor(row.gross)}`}>{amount(row.gross)}</td>
                <td className={`whitespace-nowrap py-1 pr-3 text-right ${returnColor(row.net)}`}>{row.feeMissing > 0 ? '待核对' : amount(row.net)}</td>
                <td className="whitespace-nowrap py-1 text-ink-3">
                  {row.gross == null ? <span className={row.issues > 0 ? 'text-warn' : undefined}>{row.issues > 0 ? '待核对' : '估值未知'}</span> : null}
                  {row.gross == null && row.feeMissing > 0 && ' · '}
                  {row.feeMissing > 0 ? `缺 ${row.feeMissing} 笔费用` : row.gross != null ? '正常' : null}
                </td>
              </tr>
              <tr><td colSpan={4} className="p-0">
                <div className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${expanded === row.symbol ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}><div className="min-h-0 overflow-hidden" inert={expanded !== row.symbol} aria-hidden={expanded !== row.symbol}>
                  <div className="space-y-1 border-b border-line px-2 py-2 text-ink-2">
                    {row.gross == null && <p className={row.issues > 0 ? 'text-warn' : 'text-ink-3'}>{row.issues > 0 ? '成交／持仓待核对，完整区间毛盈亏未计入汇总；曲线保留可计算的分段。' : '估值未获取，毛盈亏未计入汇总。'}</p>}
                    <p className="text-ink-3">{row.feeMissing > 0 ? `${row.feeMissing} 笔费用未知，净盈亏暂不可用。已知费用 ${amount(row.fee)}` : `费用 ${amount(row.fee)}`} {displayCurrencyUnit(row.currency)}</p>
                    {row.income !== 0 && <p>资金费与返佣净额 {amount(row.income)} {displayCurrencyUnit(row.currency)}</p>}
                    {row.contracts.map(c => <div key={c.symbol} className="flex justify-between gap-3"><span>{c.symbol}</span><span>{amount(c.gross)} {displayCurrencyUnit(c.currency)}</span></div>)}
                  </div>
                </div></div>
              </td></tr>
            </Fragment>)}</tbody>
          </table>
        </div>
        <EdgeScrollHints target={contributionsRef} label="品种贡献列表" stickyHeader className="from-bg via-bg/80" />
      </div>
      <ContributionChart rows={visible} points={points} scaleMode={scaleMode} currency={view.currency} />
    </div>}
  </section>
}
