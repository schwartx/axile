import { updateAccount } from '@/features/account/updateAccount'
import { assertPythonBaseline } from '@/components/ui/pythonWorkbenchState'
import { useSavedCodeDiff } from '@/components/ui/useSavedCodeDiff'
import { useCallback, useLayoutEffect, useState } from 'react'
import { EditError, EditLoading, EditSaveBar } from '@/features/account/editUi'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { SignalFunctionLink } from '@/features/signal/SignalFunctionLink'
import { SignalSources } from '@/features/signal/SignalSources'
import { getSignalConfig } from '@/features/signal/signalApi'
import {
  configToSignalDraft,
  signalQuoteConfig, signalQuoteErrors, type SignalConfig,
} from '@/features/signal/signalData'
import { usePolling } from '@/lib/hooks/usePolling'
import { useChannelCatalogStore } from '@/stores/channels'
import type { Account, ChannelCapability } from '@/types/api'

type SignalDataProps = {
  onExitEditor?: () => void
  id: number
  account: Account
  section: 'quotes'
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
  const configured = baseline.quoteKind === 'custom'
  const editorOnly = !!onExitEditor
  const [draft, setDraft] = useState<typeof baseline>(() => !editorOnly ? baseline : { ...baseline, quoteKind: 'custom' })
  const [showErrors, setShowErrors] = useState(false)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<Error | null>(null)
  useLayoutEffect(() => { onSavingChange?.(saving) }, [saving, onSavingChange])
  const title = '行情设置'
  const quoteErrors = signalQuoteErrors(draft)
  const valid = !Object.values(quoteErrors).some(Boolean)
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
      const updated = await updateAccount(id, { account_config: { quote_source: signalQuoteConfig(draft) } })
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
  const label = '行情来源'
  const heading = <h3 data-setting={label} className="text-base font-semibold leading-6 text-ink-1">{label}</h3>
  const functionEntry = !editorOnly && <SignalFunctionLink id={id} section={section} configured={configured} />
  return <section className="flex h-full min-h-0 flex-1 flex-col">
    {diff.modal}
    <SignalSources editorOnly={editorOnly} functionEntry={functionEntry} market={market.market ?? ''} exampleSymbols={market.portfolio?.example_symbols}
      quoteHeading={heading} quoteFooter={footer} quoteErrors={showErrors ? quoteErrors : undefined} onValidateQuotes={validate}
      value={draft} savedQuoteCode={baseline.quoteCode} onChange={update} identity={`signal:${id}`} />
  </section>
}
