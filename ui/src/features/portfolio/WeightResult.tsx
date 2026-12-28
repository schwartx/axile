import type { TargetMode } from '@/types/api'
import { Check } from 'lucide-react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { previewSymbolControls, type TrialSymbolControls } from '@/lib/api/portfolios'
import { useRead } from '@/lib/hooks/useRead'
import { WeightBars } from '@/components/viz/WeightBars'
import { formatTargetWeight, targetDirectionClass, targetWeightSummary } from './portfolioCardSummary'

/** 试跑通过的返回权重清单；结果带 / panel 已提供分层，内容不套卡片壳。 */
export function WeightResult({ controls, target, mode = 'weight', quantityUnit = '' }: {
  controls: TrialSymbolControls | null
  target: Record<string, number>; mode?: TargetMode; quantityUnit?: string
}) {
  const restricted = Boolean(controls && (controls.forbidden_symbols.length || controls.risk_symbols.length))
  const { data, error, loading, refresh } = useRead(
    signal => previewSymbolControls(target, controls!, signal),
    { queryKey: controls ? JSON.stringify([controls, target]) : '', enabled: restricted },
  )
  if (error) return <ErrorNotice title="品种控制预览失败" intent="read" error={error} variant="compact" onRetry={refresh} />
  if (loading) return <p className="text-sm text-ink-3">正在预览品种控制…</p>
  const effective = data ?? target
  const changes = data ? targetWeightSummary(target, mode).entries.filter(({ symbol }) => !effective[symbol]) : []
  const summary = targetWeightSummary(effective, mode)
  const entries = summary.entries.map(({ symbol, weight }) => [symbol, weight] as [string, number])
  return (
    <div>
      <div className="mb-2.5 flex flex-wrap items-center justify-between gap-x-5 gap-y-1.5 text-[14px]">
        <span className="flex items-center gap-1.5 font-[550] text-accent"><Check size={14} /> {controls ? '品种控制即时试算' : mode === 'quantity' ? '目标持仓' : '返回权重'}</span>
        <dl className="flex flex-wrap items-baseline justify-end gap-x-4 gap-y-1 text-ink-3">
          <div className="flex items-baseline gap-1.5">
            <dt className="sr-only">目标品种数</dt>
            <dd><span className="num text-ink-2">{summary.activeCount}</span> 个目标品种</dd>
          </div>
          {mode === 'weight' && <><div className="flex items-baseline gap-1.5">
            <dt>净敞口</dt>
            <dd className={`num ${targetDirectionClass(summary.netExposure)}`}>
              {formatTargetWeight(summary.netExposure)}
            </dd>
          </div>
          <div className="flex items-baseline gap-1.5">
            <dt>总敞口</dt>
            <dd className="num text-ink-2">{formatTargetWeight(summary.grossExposure, false)}</dd>
          </div></>}
        </dl>
      </div>
      {entries.length === 0 ? (
        changes.length === 0 && <p className="text-[14px] text-ink-3">返回空仓 {'{}'}</p>
      ) : (
        <WeightBars weights={entries} format={mode === 'quantity' ? 'quantity' : 'raw'} quantityUnit={quantityUnit} />
      )}
      {changes.length > 0 && <ul className="mt-2 border-t border-line pt-2 text-[13px]">
        {changes.map(({ symbol, weight }) => {
          const skipped = !Object.hasOwn(effective, symbol)
          const original = mode === 'quantity' ? `${weight > 0 ? '多' : '空'} ${Math.abs(weight)} ${quantityUnit}` : weight.toFixed(4)
          return <li key={symbol} className="flex flex-wrap items-center gap-x-2 py-1">
            <span className="font-medium text-ink-2">{symbol}</span>
            <span className="text-warn">{skipped ? '禁投品种' : '风险品种'}</span>
            <span className="num ml-auto text-ink-3">{original} → <span className="text-ink-1">
              {skipped ? '跳过交易' : mode === 'quantity' ? `0 ${quantityUnit}` : '0.0000'}
            </span></span>
          </li>
        })}
      </ul>}
    </div>
  )
}
