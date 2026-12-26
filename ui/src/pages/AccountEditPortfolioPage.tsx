import { updateAccount } from '@/features/account/updateAccount'
import { useCallback, useState } from 'react'
import type { Account } from '@/types/api'
import { EditLoading, EditSaveBar, Row, Toggle } from '@/features/account/editUi'
import { PortfolioChoiceList } from '@/features/portfolio/PortfolioChoiceList'
import { type AccountUpdatePayload } from '@/lib/api/accounts'
import { useBrokerCatalogStore, useBrokerDescriptor } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'

export function AccountPortfolioSettings({ account, onSaved, onSavingChange }: {
  account: Account
  onSaved: (updated: Account) => void
  onSavingChange?: (saving: boolean) => void
}) {
  const portfolios = useDomainStore(s => s.portfolios)
  const portfoliosError = useDomainStore(s => s.portfoliosError)
  const catalogLoading = useBrokerCatalogStore(s => s.loading)
  const catalogError = useBrokerCatalogStore(s => s.error)
  const broker_type = useBrokerDescriptor(account.broker_type)
  const [portfolioId, setPortfolioId] = useState(account.portfolio_id)
  const [writeEmpty, setWriteEmpty] = useState(Boolean(account.write_empty_record))
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<Error | null>(null)

  const choosePortfolio = useCallback((value: number | null) => {
    setPortfolioId(value)
    setSaveError(null)
  }, [])

  if (!broker_type && catalogLoading) return <EditLoading bare />

  const patch: AccountUpdatePayload = {}
  const changes: string[] = []
  if (portfolioId !== account.portfolio_id) {
    const portfolioName = (value: number | null) => value == null ? '未绑定' : portfolios?.find(p => p.id === value)?.name ?? `#${value}`
    patch.portfolio_id = portfolioId
    changes.push(`组合 ${portfolioName(account.portfolio_id)} → ${portfolioName(portfolioId)}`)
  }
  if (writeEmpty !== Boolean(account.write_empty_record)) {
    patch.write_empty_record = writeEmpty ? 1 : 0
    changes.push(`空仓记录 ${writeEmpty ? '关→开' : '开→关'}`)
  }
  const save = async () => {
    if (saving || !changes.length) return
    setSaveError(null)
    setSaving(true)
    onSavingChange?.(true)
    try {
      const updated = await updateAccount(account.id!, patch)
      if (!updated) return
      setPortfolioId(updated.portfolio_id)
      setWriteEmpty(Boolean(updated.write_empty_record))
      onSaved(updated)
    } catch (error) {
      setSaveError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      setSaving(false)
      onSavingChange?.(false)
    }
  }

  return <section className="mx-auto w-full max-w-[880px]">
    <fieldset disabled={saving} className="mb-5 grid w-full min-w-0 gap-6">
      <div data-setting="空仓写记录"><Row label="空仓写记录" hint="审计留痕">
        <Toggle ariaLabel="空仓写记录" on={writeEmpty} onClick={() => { setWriteEmpty(!writeEmpty); setSaveError(null) }} />
      </Row></div>
      <div className="min-w-0" data-setting="跟随组合">
        <h2 className="mb-3 text-[15px] font-semibold text-ink-1">跟随组合</h2>
        <PortfolioChoiceList compactRows includeUnbound market={account.market} selectedId={portfolioId} onSelect={choosePortfolio} />
      </div>
    </fieldset>
    {(changes.length > 0 || saving || saveError) && <EditSaveBar layout="inline" changes={changes} blocked={portfolios == null || Boolean(portfoliosError || catalogError)} saving={saving}
      onCancel={() => { if (!saving) { choosePortfolio(account.portfolio_id); setWriteEmpty(Boolean(account.write_empty_record)) } }}
      onSave={() => void save()} error={saveError} />}
  </section>
}
