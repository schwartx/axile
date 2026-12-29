import { formatObservedAt } from '@/lib/scheduleTime'
import { memo, useId, useRef, type ReactNode, type Ref } from 'react'
import { Check, Code2 } from 'lucide-react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { OverflowText } from '@/components/ui/OverflowText'
import { Skeleton, SkeletonGroup } from '@/components/ui/Skeleton'
import { TargetChips } from '@/features/portfolio/TargetChips'
import { formatTargetWeight, targetDirectionClass } from '@/features/portfolio/portfolioCardSummary'
import { portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import type { PortfolioTargetFetch } from '@/features/portfolio/usePortfoliosTargets'
import { useDomainStore } from '@/stores/domain'
import { marketLabel, useBrokerCatalogStore } from '@/stores/brokers'
import type { PortfolioLite } from '@/types/api'

export function PortfolioChoiceOption({ compactRows = false, groupName, inputRef, title, selected, disabled, onSelect, meta, details, action, time }: {
  compactRows?: boolean
  groupName: string
  inputRef?: Ref<HTMLInputElement>
  title: string
  selected: boolean
  disabled?: boolean
  onSelect: () => void
  meta?: ReactNode
  details?: ReactNode
  action?: ReactNode
  time?: ReactNode
}) {
  const id = useId()
  return <div className={`@container relative grid min-w-0 items-center gap-x-2.5 rounded-card ${compactRows ? 'min-h-9 grid-cols-[minmax(0,1fr)_auto] px-3 py-1.5' : 'min-h-11 grid-cols-[1rem_minmax(0,1fr)_auto] px-3.5 py-2.5'} transition-colors has-[input:focus-visible]:outline-2 has-[input:focus-visible]:outline-accent motion-reduce:transition-none ${selected ? 'bg-selection' : 'bg-card hover:bg-card-hover'}`}>
    <input ref={inputRef} id={id} type="radio" name={groupName} aria-label={title} checked={selected} disabled={disabled} onChange={onSelect}
      className={compactRows ? 'sr-only' : 'relative z-2 m-0 size-4 cursor-pointer appearance-none rounded-full border border-ink-3 bg-transparent bg-clip-content p-[3px] checked:border-accent checked:bg-accent focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-default forced-colors:appearance-auto forced-colors:p-0'} />
    <div className="flex min-w-0 items-center gap-2">
      <label htmlFor={id} className="min-w-0 cursor-pointer text-[15px] font-semibold text-ink-1 after:absolute after:inset-0 after:z-1 after:rounded-card">
        <OverflowText text={title} className="relative z-2" />
      </label>
      {meta}
      {compactRows && selected && <Check size={15} aria-hidden className="shrink-0 text-accent" />}
    </div>
    {action}
    {details && <div className={`portfolio-target relative mt-1 flex min-w-0 items-center ${compactRows ? 'col-start-1 min-h-5' : 'col-start-2 h-6'}`}>{details}</div>}
    {time && <label htmlFor={id} className={`relative z-2 mt-1 cursor-pointer justify-self-end whitespace-nowrap text-xs tabular-nums text-ink-3 ${compactRows ? 'self-start leading-[22px]' : ''}`}>{time}</label>}
  </div>
}

/** 选择与代码预览独立；只读快照，不在向导里执行策略。 */
export const PortfolioChoiceCard = memo(function PortfolioChoiceCard({ compactRows = false, showTargetSkeleton, groupName, portfolio, selected, target, onRetry, onSelect, onPreview }: {
  compactRows?: boolean
  showTargetSkeleton?: boolean
  groupName: string
  portfolio: PortfolioLite
  selected: boolean
  target?: PortfolioTargetFetch
  onRetry: (id: number) => Promise<void>
  onSelect: (id: number | null) => void
  onPreview: (portfolio: PortfolioLite) => void
}) {
  const choice = useRef<HTMLInputElement>(null)
  const accounts = useDomainStore((state) => state.accounts)
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const contextBroker = accounts?.find((account) => account.account_id === target?.snapshot?.context_account_id)?.broker_type
  const quantityUnit = portfolioQuantityUnit(brokers ?? [], portfolio.market, contextBroker)
  const state = target?.state ?? { kind: portfolio.id == null ? 'uncalculated' : 'loading' }
  const calculated = state.kind === 'ready' || state.kind === 'empty'
  const summary = state.kind === 'ready' ? state.summary : null
  const holdings = state.kind === 'empty' ? '目标为空仓'
    : state.kind === 'loading' ? (showTargetSkeleton ? null : '加载目标持仓…')
    : state.kind === 'unavailable' ? '目标持仓暂不可用'
    : '尚无目标持仓'

  return (
    <div className="min-w-0">
      <PortfolioChoiceOption compactRows={compactRows} groupName={groupName} inputRef={choice} title={portfolio.name} selected={selected} disabled={portfolio.id == null} onSelect={() => onSelect(portfolio.id)}
        meta={<>
          <span className="shrink-0 rounded-md bg-fill px-1.5 py-0.5 text-xs text-ink-2">{marketLabel(portfolio.market)}</span>
          {summary && <span className="portfolio-target-summary hidden shrink-0 items-center gap-2 text-xs text-ink-3 @min-[24rem]:inline-flex">
            <span>{summary.activeCount} 个品种</span>
            {summary.mode !== 'quantity' && <span className="hidden gap-2 @min-[38rem]:inline-flex">
              <span>总敞口 {formatTargetWeight(summary.grossExposure, false)}</span>
              <span>净敞口 <span className={targetDirectionClass(summary.netExposure)}>{formatTargetWeight(summary.netExposure)}</span></span>
            </span>}
          </span>}
          {portfolio.description && <OverflowText text={portfolio.description} className="hidden min-w-0 flex-1 text-xs text-ink-3 @min-[38rem]:block" />}
        </>}
        details={<>
          {showTargetSkeleton && <SkeletonGroup label="加载目标持仓"
            className={`portfolio-target-skeleton absolute inset-0 flex-wrap content-start gap-1.5 overflow-hidden pt-px ${state.kind === 'loading' ? 'flex' : 'hidden opacity-0'}`}>
            <Skeleton className="h-[22px] w-24" />
            <Skeleton className="h-[22px] w-20" />
            <Skeleton className="h-[22px] w-28" />
            <Skeleton className="h-[22px] w-24" />
          </SkeletonGroup>}
          {summary ? <TargetChips entries={summary.entries} quantityUnit={quantityUnit} expandable={compactRows} compact />
            : holdings && <span aria-busy={state.kind === 'loading'} className="truncate text-[13px] text-ink-3">{holdings}</span>}
        </>}
        action={<button type="button" aria-label={`预览代码：${portfolio.name}`} onClick={() => onPreview(portfolio)}
          className="relative z-2 inline-flex min-h-7 min-w-7 cursor-pointer items-center justify-center gap-1 justify-self-end rounded-md px-1.5 text-[13px] text-ink-2 hover:bg-fill hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent">
          <Code2 size={15} aria-hidden /><span className="hidden @min-[23rem]:inline">代码</span>
        </button>}
        time={calculated && <time dateTime={state.calculatedAt} title={`最近成功计算：${state.calculatedAt}`}>{formatObservedAt(state.calculatedAt)}</time>}
      />
      {target?.error && <ErrorNotice hasData={target.snapshot != null} intent="read" title={`${portfolio.name} 目标持仓读取失败`}
        error={target.error} evidence={[{ label: '组合 ID', value: String(portfolio.id) }]} variant={target.snapshot ? 'stale' : 'compact'}
        updatedAt={target.updatedAt} contextKey={portfolio.id ?? undefined} onRetry={() => {
          // 开始重试后按钮就会消失。先把焦点留在本行，聚焦本身不改变选择。
          choice.current?.focus()
          return onRetry(portfolio.id!)
        }} />}
    </div>
  )
})
