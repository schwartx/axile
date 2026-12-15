import { assertPythonBaseline } from '@/components/ui/pythonWorkbenchState'
import { useSavedCodeDiff } from '@/components/ui/useSavedCodeDiff'
import { useCallback, useLayoutEffect, useState } from 'react'
import { EditError, EditLoading, EditSaveBar } from '@/features/account/editUi'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { SignalAssetsSetup } from '@/features/signal/SignalAssetsSetup'
import { SignalFunctionLink } from '@/features/signal/SignalFunctionLink'
import { SignalSources } from '@/features/signal/SignalSources'
import { getSignalConfig } from '@/features/signal/signalApi'
import {
  configToSignalDraft, signalAccountConfig, signalAccountErrors,
  signalQuoteConfig, signalQuoteErrors, type SignalConfig,
} from '@/features/signal/signalData'
import { updateAccount } from '@/lib/api/accounts'
import { usePolling } from '@/lib/hooks/usePolling'
import { useChannelCatalogStore } from '@/stores/channels'
import type { Account, ChannelCapability } from '@/types/api'

type SignalDataProps = {
  onExitEditor?: () => void
  id: number
  account: Account
  section: 'quotes' | 'assets'
  onSaved: (updated: Account) => void
  onSavingChange?: (saving: boolean) => void
}

export function SignalAccountDataPage(props: SignalDataProps) {
  const { id, account } = props
  const config = usePolling(useCallback((signal: AbortSignal) => getSignalConfig(id, signal), [id]),
    { queryKey: `signal-settings:${id}`, intervalMs: 0 })
  const channels = useChannelCatalogStore((state) => state.channels)
  const market = portfolioMarketDescriptor(channels ?? [], account.market)
  const catalogError = useChannelCatalogStore((state) => state.error)
  const refreshCatalog = useChannelCatalogStore((state) => state.refresh)
  if (config.data && market) return <SignalDataEditor {...props} market={market} initial={config.data.account_config} />
  return <section>
    {config.error ? <EditError error={config.error} onRetry={config.refresh} />
      : !market && (catalogError || channels)
        ? <EditError error={catalogError ?? new Error('所选市场未注册')} onRetry={refreshCatalog} />
        : <EditLoading bare />}
  </section>
}

function SignalDataEditor({ onExitEditor, id, account, section, market, initial, onSaved, onSavingChange }: SignalDataProps & {
  market: ChannelCapability
  initial: SignalConfig
}) {
  const diff = useSavedCodeDiff()
  const [baseline, setBaseline] = useState(() => ({
    ...configToSignalDraft(initial), currency: initial.manual_assets?.currency ?? market.currency,
    quoteChannel: market.channel, executionTimeout: String(account.execution_timeout),
  }))
  const quotes = section === 'quotes'
  const configured = quotes ? baseline.quoteKind === 'custom' : baseline.mode === 'function'
  const editorOnly = !!onExitEditor
  const [draft, setDraft] = useState<typeof baseline>(() => !editorOnly ? baseline : quotes
    ? { ...baseline, quoteKind: 'custom' } : { ...baseline, mode: 'function' })
  const [showErrors, setShowErrors] = useState(false)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<Error | null>(null)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const title = quotes ? '行情设置' : '资金与持仓'
  const quoteErrors = signalQuoteErrors(draft)
  const assetErrors = signalAccountErrors(draft, account.market)
  const valid = !Object.values(quotes ? quoteErrors : assetErrors).some(Boolean)
  const dirty = JSON.stringify(draft) !== JSON.stringify(baseline)
  const validate = () => { setShowErrors(true); return valid }
  const update = (next: typeof draft) => {
    setDraft(next)
    setError(null)
    if (draft.mode !== next.mode || draft.quoteKind !== next.quoteKind) setShowErrors(false)
  }
  const save = async () => {
    if (saving || !dirty || !validate()) return
    setSaving(true)
    setError(null)
    try {
      const account_config = quotes ? { quote_source: signalQuoteConfig(draft) } : signalAccountConfig(draft, account.market)
      const changeTimeout = !quotes && draft.mode === 'manual' && draft.followTarget && draft.followAccountId != null
        && market.market === 'ctp' && draft.executionTimeout !== baseline.executionTimeout
      const updated = await updateAccount(id, { account_config, ...(changeTimeout ? { execution_timeout: Number(draft.executionTimeout) } : {}) })
      const field = quotes ? 'quoteCode' : 'accountCode'
      if (editorOnly && configured) diff.show(baseline[field], draft[field], async previous => {
        const { account_config: current } = await getSignalConfig(id)
        const quoteCode = current.quote_source.kind === 'custom' ? current.quote_source.code : null
        assertPythonBaseline(quotes ? quoteCode : current.account_code, draft[field])
        const restored = await updateAccount(id, { account_config: quotes ? { quote_source: { kind: 'custom', code: previous } } : { account_code: previous } })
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
    {editorOnly && !configured && !quotes && <p className="mb-3 text-sm text-warn">
      切换后将清除手动录入的资金与持仓，并关闭跟随目标。
    </p>}
    <EditSaveBar layout="inline" changes={dirty ? [`${title}已改`] : []} saving={saving}
      saveLabel={editorOnly && !configured ? '保存并切换' : '保存'}
      onCancel={onExitEditor && !configured ? onExitEditor : () => { setDraft(baseline); setShowErrors(false); setError(null) }}
      onSave={() => void save()} error={error} />
  </>
  const label = quotes ? '行情来源' : '账户数据来源'
  const heading = <h3 data-setting={label} className="text-base font-semibold leading-6 text-ink-1">{label}</h3>
  const functionEntry = !editorOnly && <SignalFunctionLink id={id} section={section} configured={configured} />
  return <section className="flex h-full min-h-0 flex-1 flex-col">
    {diff.modal}
    {quotes ? <SignalSources editorOnly={editorOnly} functionEntry={functionEntry} market={market.market ?? ''} exampleSymbols={market.portfolio?.example_symbols}
      quoteHeading={heading} quoteFooter={footer} quoteErrors={showErrors ? quoteErrors : undefined} onValidateQuotes={validate}
      value={draft} savedQuoteCode={baseline.quoteCode} onChange={update} identity={`signal:${id}`} />
      : <SignalAssetsSetup editorOnly={editorOnly} functionEntry={functionEntry} value={draft} errors={assetErrors} showErrors={showErrors} name={account.name}
        market={account.market} heading={heading} footer={footer} identity={`signal:${id}:account`} savedCode={baseline.accountCode}
        onChange={(patch) => update({ ...draft, ...patch })} onMissingCode={() => setShowErrors(true)} />}
  </section>
}
