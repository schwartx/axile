import { useEffect, useId, useRef, useState } from 'react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { InputHint } from '@/components/ui/InputHint'
import { MarketChoiceGroup } from '@/features/portfolio/MarketChoiceGroup'
import {
  portfolioMarketOptions,
  portfolioTemplate,
} from '@/features/portfolio/portfolioMarkets'
import { createPortfolio, createPortfolioCopy } from '@/lib/api/portfolios'
import { marketLabel, useBrokerCatalogStore } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import type { Portfolio, PortfolioLite } from '@/types/api'

/**
 * 新建组合弹层：只定「组合是什么」（名称 + 市场），确认即以市场模板落库；
 * 代码是迭代物，留给编辑器工作台。市场是目标函数的定义域（模板、示例品种、
 * 试跑上下文都由它派生），因此创建后固定不可改。
 */
export function CreatePortfolioModal({
  open,
  onClose,
  onCreated,
  duplicateFrom = null,
  accountMarket,
}: {
  open: boolean
  onClose: () => void
  /** 已创建的组合；由调用方决定去向（进编辑器 / 选入账户向导）。 */
  onCreated: (created: Portfolio) => void
  duplicateFrom?: PortfolioLite | null
  accountMarket?: string
}) {
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const loading = useBrokerCatalogStore((state) => state.loading)
  const catalogError = useBrokerCatalogStore((state) => state.error)
  const refreshCatalog = useBrokerCatalogStore((state) => state.refresh)
  const refreshPortfolios = useDomainStore((state) => state.refreshPortfolios)
  const toast = useToastStore((state) => state.toast)

  const markets = portfolioMarketOptions(brokers ?? []).filter(option => !accountMarket || option.value === accountMarket)
  const [name, setName] = useState('')
  const [market, setMarket] = useState('')
  const [submitting, setSubmitting] = useState(false)
  const [createError, setCreateError] = useState<Error | null>(null)
  const formId = useId()
  const nameRef = useRef<HTMLInputElement>(null)

  const selected = markets.find((option) => option.value === market) ?? null
  const canCreate = Boolean(name.trim()) && (duplicateFrom != null || selected != null) && !submitting

  // 每次打开都初始化草稿，新建时缺省选第一个市场。
  useEffect(() => {
    if (!open) return
    setName(duplicateFrom ? `${duplicateFrom.name} 副本` : '')
    setMarket('')
    setCreateError(null)
    setSubmitting(false)
  }, [open, duplicateFrom])

  useEffect(() => {
    if (open && market === '' && markets.length > 0) setMarket(markets[0]!.value)
  }, [open, market, markets])

  const doCreate = async () => {
    if (!canCreate || (!duplicateFrom && !selected)) return
    setSubmitting(true)
    setCreateError(null)
    try {
      const created = duplicateFrom
        ? await createPortfolioCopy(duplicateFrom, name.trim())
        : await createPortfolio({
            name: name.trim(),
            market: selected!.value,
            custom_calc_py_code: portfolioTemplate(selected!),
          })
      toast(duplicateFrom ? '组合已复制' : '组合已创建')
      void refreshPortfolios()
      onCreated(created)
    } catch (error) {
      setCreateError(error instanceof Error ? error : new Error(String(error)))
      setSubmitting(false)
    }
  }

  return (
    <CenteredModal
      open={open}
      title={duplicateFrom ? '复制组合' : '新建组合'}
      subtitle={duplicateFrom
        ? `从「${duplicateFrom.name}」复制已保存的组合定义；账户绑定和目标快照不会复制。`
        : '定好名称与市场即可创建；目标代码在编辑器里写，从市场模板起步。'}
      onClose={onClose}
      closeDisabled={submitting}
      initialFocusRef={nameRef}
      widthClassName="w-[560px]"
      footer={
        <div className="flex justify-end gap-2 border-t border-line px-5 py-3">
          <button type="button" onClick={onClose} disabled={submitting}
            className="cursor-pointer rounded-[9px] px-4 py-2 text-sm text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-45">
            取消
          </button>
          <button type="submit" form={formId} disabled={!canCreate}
            className="cursor-pointer rounded-[9px] bg-accent-solid px-4 py-2 text-sm font-semibold text-on-accent focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45">
            {submitting ? (duplicateFrom ? '复制中…' : '创建中…') : (duplicateFrom ? '复制并编辑' : '创建并编辑')}
          </button>
        </div>
      }
    >
      <form id={formId} className="pb-3" onSubmit={(event) => { event.preventDefault(); void doCreate() }}>
        <label className="mb-1.5 block text-sm text-ink-2" htmlFor="create-portfolio-name">组合名称</label>
        <div className="relative">
          <input
            id="create-portfolio-name"
            ref={nameRef}
            className="w-full rounded-[9px] border border-ink-3/30 bg-field px-3 py-2 text-[15px] outline-none focus:border-accent disabled:opacity-45"
            value={name}
            onChange={(event) => {
              setName(event.target.value)
              setCreateError(null)
            }}
            disabled={submitting}
          />
          <InputHint inputId="create-portfolio-name" value={name} suggestion="我的趋势组合" disabled={submitting}
            className="left-[13px] text-[15px]" onFill={(value) => { setName(value); setCreateError(null) }} />
        </div>
        <div className="mt-4 mb-1.5 flex items-baseline justify-between gap-3">
          <span className="text-sm text-ink-2">市场</span>
          <span className="text-xs text-ink-3">创建后固定，不可更改</span>
        </div>
        {duplicateFrom ? (
          <div className="rounded-lg bg-field px-3 py-2 text-sm">{marketLabel(duplicateFrom.market)}</div>
        ) : (
          <>
            <MarketChoiceGroup value={market} options={markets} onChange={(value) => {
              setMarket(value)
              setCreateError(null)
            }} />
            {loading && markets.length === 0 && <p className="mt-2 text-sm text-ink-2">加载市场…</p>}
            <ErrorNotice intent="read" embedded title="市场目录加载失败" error={markets.length === 0 ? catalogError : null} onRetry={refreshCatalog} />
          </>
        )}
        <ErrorNotice intent="mutation" embedded title={duplicateFrom ? '复制组合失败' : '创建组合失败'} error={createError} variant="mutation" onRetry={() => void doCreate()} />
      </form>
    </CenteredModal>
  )
}
