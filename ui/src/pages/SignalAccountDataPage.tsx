import { notifyAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { updateAccount } from '@/features/account/updateAccount'
import { assertPythonBaseline } from '@/components/ui/pythonWorkbenchState'
import { useSavedCodeDiff } from '@/components/ui/useSavedCodeDiff'
import { useCallback, useLayoutEffect, useState } from 'react'
import { EditError, EditLoading, EditSaveBar } from '@/features/account/editUi'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { SignalFunctionLink } from '@/features/signal/SignalFunctionLink'
import { SignalParameterFields } from '@/features/signal/SignalContractRules'
import { SignalSources } from '@/features/signal/SignalSources'
import { getSignalConfig } from '@/features/signal/signalApi'
import {
  signalSettingsDraft, parameterConfig, parameterError,
  signalQuoteConfig, signalQuoteErrors, type SignalSettings,
} from '@/features/signal/signalData'
import { getAccount, UnconfirmedConfig } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import { useBrokerCatalogStore } from '@/stores/brokers'
import type { Account, BrokerCapability } from '@/types/api'

type SignalDataProps = {
  onExitEditor?: () => void
  id: number
  account: Account
  section: 'quotes' | 'parameters'
  onSaved: (updated: Account) => void
  onSavingChange?: (saving: boolean) => void
}

export function SignalAccountDataPage(props: SignalDataProps) {
  const { id, account } = props
  const config = useRead(useCallback((signal: AbortSignal) => getSignalConfig(id, signal), [id]),
    { queryKey: `signal-settings:${id}` })
  const brokers = useBrokerCatalogStore((state) => state.brokers)
  const market = portfolioMarketDescriptor(brokers ?? [], account.market)
  const catalogError = useBrokerCatalogStore((state) => state.error)
  const refreshCatalog = useBrokerCatalogStore((state) => state.refresh)
  if (config.data && market) return <SignalDataEditor {...props} market={market} initial={config.data.account_config} />
  return <section>
    {config.error ? <EditError error={config.error} onRetry={config.refresh} />
      : !market && (catalogError || brokers)
        ? <EditError error={catalogError ?? new Error('所选市场未注册')} onRetry={refreshCatalog} />
        : <EditLoading bare />}
  </section>
}

function SignalDataEditor({ onExitEditor, id, account, section, market, initial, onSaved, onSavingChange }: SignalDataProps & {
  market: BrokerCapability
  initial: SignalSettings
}) {
  const diff = useSavedCodeDiff()
  const parameters = section === 'parameters'
  const domestic = account.market === 'cn_futures'
  const [baseline, setBaseline] = useState(() => ({
    ...signalSettingsDraft(initial, market.currency),
    quoteBroker: domestic ? 'ctp' : initial.contract_rules?.broker_type ?? market.broker_type,
    executionTimeout: String(account.execution_timeout),
  }))
  const configured = baseline.quoteKind === 'custom'
  const editorOnly = !!onExitEditor
  const [draft, setDraft] = useState<typeof baseline>(() => !editorOnly ? baseline : { ...baseline, quoteKind: 'custom' })
  const [showErrors, setShowErrors] = useState(false)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<Error | null>(null)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const title = parameters ? '合约参数' : '行情设置'
  const quoteErrors = signalQuoteErrors(draft)
  const issue = parameters ? parameterError(draft, domestic) : undefined
  const valid = parameters ? !issue : !Object.values(quoteErrors).some(Boolean)
  const dirty = JSON.stringify(draft) !== JSON.stringify(baseline)
  const validate = () => { setShowErrors(true); return valid }
  const update = (next: typeof draft) => {
    setDraft(next)
    setError(null)
    if (draft.quoteKind !== next.quoteKind) setShowErrors(false)
  }
  const save = async () => {
    if (saving || !dirty || !validate()) return
    setSaving(true)
    setError(null)
    try {
      const account_config = parameters ? parameterConfig(draft, domestic) : { quote_source: signalQuoteConfig(draft) }
      const updated = await updateAccount(id, { account_config }).catch(async cause => {
        // 参数变更会切换账户进程，旧进程可能在回执送达前退出。只核对，不重复提交。
        if (!parameters || !(cause instanceof UnconfirmedConfig)) throw cause
        const { account_config: current } = await getSignalConfig(id)
        const actual = parameterConfig(signalSettingsDraft(current), domestic)
        if (JSON.stringify(actual) !== JSON.stringify(account_config)) throw cause
        const confirmed = await getAccount(id)
        notifyAccountSettingsSave(id, confirmed)
        return confirmed
      })
      if (!updated) return
      const field = 'quoteCode'
      if (editorOnly && configured) diff.show(baseline[field], draft[field], async previous => {
        const { account_config: current } = await getSignalConfig(id)
        const quoteCode = current.quote_source.kind === 'custom' ? current.quote_source.code : null
        assertPythonBaseline(quoteCode, draft[field])
        const restored = await updateAccount(id, { account_config: { quote_source: { kind: 'custom', code: previous } } })
        if (!restored) return
        setBaseline(value => ({ ...value, [field]: previous }))
        setDraft(value => value[field] === draft[field] ? { ...value, [field]: previous } : value)
        onSaved(restored)
      })
      setBaseline(draft)
      onSaved(updated)
    } catch (cause) {
      setError(cause instanceof Error ? cause : new Error(String(cause)))
    } finally {
      setSaving(false)
    }
  }
  const footer = <>
    <EditSaveBar layout="inline" changes={dirty ? [`${title}已改`] : []} saving={saving}
      saveLabel={editorOnly && !configured ? '保存并切换' : '保存'}
      onCancel={onExitEditor && !configured ? onExitEditor : () => { setDraft(baseline); setShowErrors(false); setError(null) }}
      onSave={() => void save()} error={error} />
  </>
  if (section === 'parameters') return <section className="flex h-full min-h-0 flex-col">
    <div data-setting="合约参数" className="min-h-0 flex-1 overflow-y-auto [scrollbar-gutter:stable]">
      <div className={domestic ? undefined : 'mx-auto flex h-full max-w-[840px] flex-col [--contract-height:none]'}>
        <SignalParameterFields value={draft} domestic={domestic} onChange={patch => update({ ...draft, ...patch })} />
        {showErrors && issue && <p role="alert" className="mt-2 text-sm text-warn">{issue}</p>}
      </div>
    </div>
    {footer}
  </section>
  const label = '行情来源'
  const heading = <h3 data-setting={label} className="text-base font-semibold leading-6 text-ink-1">{label}</h3>
  const functionEntry = !editorOnly && <SignalFunctionLink id={id} section={section} configured={configured} />
  return <section className="flex h-full min-h-0 flex-1 flex-col">
    {diff.modal}
    <SignalSources editorOnly={editorOnly} functionEntry={functionEntry} market={account.market} exampleSymbols={market.portfolio?.example_symbols}
      quoteHeading={heading} quoteFooter={footer} quoteErrors={showErrors ? quoteErrors : undefined} onValidateQuotes={validate}
      value={draft} savedQuoteCode={baseline.quoteCode} onChange={update} identity={`signal:${id}`} />
  </section>
}
