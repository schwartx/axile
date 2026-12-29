import { Check } from 'lucide-react'
import { useId, useState } from 'react'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { usePortfoliosTargets } from '@/features/portfolio/usePortfoliosTargets'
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
    className="inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2 py-1 text-[13px] text-ink-2 hover:bg-fill focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent disabled:opacity-45">
    {selected && <Check size={14} aria-hidden />}不绑定组合
  </button>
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

  return (
    <div className="grid grid-cols-1 gap-3">
      <ErrorNotice intent="read" title="组合列表加载失败" error={error} onRetry={refresh} />
      {portfolios == null && !error && <p className="text-[15px] text-ink-2">加载组合…</p>}
      {portfolios?.length === 0 && <p className="text-[15px] text-ink-2">{emptyMessage ?? (market === undefined ? '还没有组合。' : '该市场还没有组合。')}</p>}
      <fieldset aria-label="选择组合" disabled={Boolean(error)} className="grid min-w-0 grid-cols-1 gap-1.5">
        {includeUnbound && <PortfolioChoiceOption compactRows={compactRows} groupName={groupName} title="不绑定组合" selected={selectedId == null}
          disabled={portfolios == null} onSelect={() => onSelect(null)} />}
        {portfolios?.map((p) => (
          <PortfolioChoiceCard compactRows={compactRows} showTargetSkeleton={showTargetSkeleton} key={p.id} groupName={groupName} portfolio={p} selected={selectedId === p.id && p.id != null}
            target={p.id == null ? undefined : states[p.id]} onRetry={retryTarget} onSelect={onSelect} onPreview={setPreview} />
        ))}
        {preview && <PortfolioCodePreview portfolio={preview} selected={selectedId === preview.id && preview.id != null}
          onClose={() => setPreview(null)} onSelect={() => { onSelect(preview.id); setPreview(null) }} />}
      </fieldset>
    </div>
  )
}
