import { useId, useMemo, useState } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { usePortfoliosTargets, type PortfolioTargetFetch } from '@/features/portfolio/usePortfoliosTargets'
import { PortfolioCodePreview } from '@/features/portfolio/PortfolioCodePreview'
import { PortfolioChoiceCard, PortfolioChoiceOption } from '@/features/setup/PortfolioChoiceCard'
import { useDomainStore } from '@/stores/domain'
import type { PortfolioLite } from '@/types/api'

export function NoPortfolioButton({ selected, onSelect, disabled }: {
  selected: boolean
  onSelect: () => void
  disabled?: boolean
}) {
  return <button type="button" aria-pressed={selected} disabled={disabled} onClick={onSelect}
    className={`inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-md border px-2 text-[13px] transition-colors duration-200 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:opacity-45 ${selected
      ? 'border-accent bg-accent-soft font-semibold text-ink-1'
      : 'border-transparent text-ink-2 hover:bg-fill'}`}>
    <span aria-hidden className={`grid size-4 place-items-center rounded-full border transition-colors duration-200 motion-reduce:transition-none ${selected ? 'border-accent' : 'border-ink-2'}`}>
      <span className={`size-2 rounded-full border-4 border-accent transition-transform duration-200 motion-reduce:transition-none ${selected ? 'scale-100' : 'scale-0'}`} />
    </span>
    不绑定组合
  </button>
}

function quantityContext(target?: PortfolioTargetFetch) {
  return target?.state.kind === 'ready' && target.state.summary.mode === 'quantity' ? target.snapshot?.context_account_id : null
}

/** 开户与改绑共用组合列表；选择只更新调用方草稿，预览只读。 */
export function PortfolioChoiceList({ selectedId, onSelect, market, emptyMessage, compactRows = false, includeUnbound = false, showTargetSkeleton = false }: {
  selectedId: number | null
  onSelect: (id: number | null) => void
  market?: string
  emptyMessage?: string
  compactRows?: boolean
  includeUnbound?: boolean
  showTargetSkeleton?: boolean
}) {
  const allPortfolios = useDomainStore((s) => s.portfolios)
  const portfolios = market === undefined ? allPortfolios : allPortfolios?.filter(item => item.market === market)
  const error = useDomainStore((s) => s.portfoliosError)
  const refresh = useDomainStore((s) => s.refreshPortfolios)
  const [preview, setPreview] = useState<PortfolioLite | null>(null)
  const groupName = useId()
  const { states, refresh: retryTarget } = usePortfoliosTargets(
    portfolios?.map(p => p.id) ?? [],
    portfolios?.map(p => `${p.id}:${p.updated_at}`).join(','),
  )
  const needsAccounts = Object.values(states).some(target => quantityContext(target) != null)
  const accounts = useDomainStore(s => needsAccounts ? s.accounts : null)
  const brokers = useMemo(() => accounts && new Map(accounts.map(a => [a.account_id, a.broker_type])), [accounts])

  return (
    <div className="grid grid-cols-1 gap-3">
      <ErrorNotice intent="read" title="组合列表加载失败" error={error} onRetry={refresh} />
      {portfolios == null && !error && <p className="text-[15px] text-ink-2">加载组合…</p>}
      {portfolios?.length === 0 && <p className="text-[15px] text-ink-2">{emptyMessage ?? (market === undefined ? '还没有组合。' : '该市场还没有组合。')}</p>}
      <fieldset aria-label="选择组合" disabled={Boolean(error)} className="grid min-w-0 grid-cols-1 gap-1.5">
        {includeUnbound && <PortfolioChoiceOption compactRows={compactRows} groupName={groupName} title="不绑定组合" selected={selectedId == null}
          disabled={portfolios == null} onSelect={() => onSelect(null)} />}
        {portfolios?.map((p) => {
          const target = p.id == null ? undefined : states[p.id]
          const contextId = quantityContext(target)
          return <PortfolioChoiceCard compactRows={compactRows} showTargetSkeleton={showTargetSkeleton} key={p.id} groupName={groupName} portfolio={p} selected={selectedId === p.id && p.id != null}
            target={target} contextBroker={contextId == null ? undefined : brokers?.get(contextId)}
            onRetry={retryTarget} onSelect={onSelect} onPreview={setPreview} />
        })}
        {preview && <PortfolioCodePreview portfolio={preview} selected={selectedId === preview.id && preview.id != null}
          onClose={() => setPreview(null)} onSelect={() => { onSelect(preview.id); setPreview(null) }} />}
      </fieldset>
    </div>
  )
}
