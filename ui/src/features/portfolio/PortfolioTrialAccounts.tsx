import { useAccountSummaries } from '@/lib/api/accountWatch'
import { updateAccount } from '@/features/account/updateAccount'
import { SIGNAL_CHANNEL } from '@/features/signal/signalData'
import { Settings } from 'lucide-react'
import { useCallback, useEffect, useState } from 'react'
import { Chip } from '@/components/ui/Card'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { OverflowText } from '@/components/ui/OverflowText'
import { Select } from '@/components/ui/Select'
import { AccountLeveragePopover } from '@/features/account/AccountLeveragePopover'
import { AccountSymbolsPopover, type SymbolDraft } from '@/features/account/AccountSymbolsDialog'
import { notifyAccountSettingsSave, subscribeAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { usePolling } from '@/lib/hooks/usePolling'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { describeLeverage, describeSymbolControl, writeAccountConfigSummary } from '@/features/account/configSummary'
import { connectionLabel } from '@/features/account/connectionProblem'
import { useConnectionFeedback } from '@/features/account/useConnectionFeedback'
import { channelLabel } from '@/features/dashboard/display'
import { usePythonSave } from '@/components/ui/pythonWorkbenchState'
import type { TrialSymbolControls } from '@/lib/api/portfolios'
import { getAccount } from '@/lib/api/accounts'
import { useChannelCatalogStore, useChannelDescriptor } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import { useSimulationAccounts } from '@/stores/simulationAccounts'
import { SimulationAccountModal } from '@/features/portfolio/SimulationAccountModal'
import { useLiveConnection } from '@/stores/liveConnection'
import type { AccountDashboardItem, ChannelCapability, SimulationAccount, TrialLeverageOverrides } from '@/types/api'
import { portfolioMarketDescriptor } from './portfolioMarkets'

const textAction = 'min-w-0 cursor-pointer rounded px-1.5 py-1 text-left text-[12.5px] text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent disabled:cursor-default disabled:opacity-45'

function TrialAccountConfig({ account, disabled, onLeverageChange, onControlsChange, symbols, onSymbolsChange }: {
  symbols: SymbolDraft | null
  onSymbolsChange: (draft: SymbolDraft | null) => void
  account: AccountDashboardItem
  disabled: boolean
  onControlsChange: (controls: TrialSymbolControls | null) => void
  onLeverageChange: (id: number | null, overrides: TrialLeverageOverrides | null, invalid: boolean) => void
}) {
  const id = account.account_id
  const channel = useChannelDescriptor(account.trade_channel)
  const signal = account.trade_channel === SIGNAL_CHANNEL
  const market = useChannelCatalogStore(state => signal ? portfolioMarketDescriptor(state.channels ?? [], account.market) : undefined)
  const descriptor = signal ? channel && market && { ...channel, ui: market.ui } : channel
  const showShort = descriptor?.ui.show_short_leverage ?? !signal
  const { data, loading, error, refresh } = usePolling(useCallback((abort: AbortSignal) => getAccount(id, abort), [id]), {
    queryKey: `trial-account:${id}`, intervalMs: 15000,
  })
  const [revision, setRevision] = useState(0)
  const [leverageDraft, setLeverageDraft] = useState<{
    overrides: TrialLeverageOverrides | null
    invalid: boolean
    changes: TrialLeverageOverrides
  } | null>(null)
  const overrides = leverageDraft?.overrides
  const saveState = usePythonSave()
  const apply = (next: TrialLeverageOverrides | null, invalid: boolean, changes: TrialLeverageOverrides) => {
    setLeverageDraft(next || invalid ? { overrides: next, invalid, changes } : null)
    onLeverageChange(id, next, invalid)
    saveState.clearError()
  }
  const reset = () => {
    apply(null, false, {})
    onSymbolsChange(null)
    setRevision(value => value + 1)
  }
  const save = () => saveState.save(!symbols?.editing && !leverageDraft?.invalid, async () => {
    const updated = await updateAccount(id, { ...leverageDraft?.changes, ...symbols?.patch })
    if (!updated) return
    await refresh()
    notifyAccountSettingsSave(id, updated)
    void useDomainStore.getState().refreshAccounts()
    reset()
  })
  useEffect(() => () => onLeverageChange(id, null, false), [id, onLeverageChange])
  useEffect(() => subscribeAccountSettingsSave(id, updated => {
    writeAccountConfigSummary(id, updated, { showShortLeverage: showShort })
    useDomainStore.setState(state => ({ accounts: state.accounts?.map(item => item.account_id === id
      ? { ...item, long_leverage: updated.long_leverage, short_leverage: updated.short_leverage } : item) ?? null }))
    if (!saveState.saving) void refresh()
  }), [id, refresh, showShort, saveState.saving])
  const leverage = describeLeverage(
    overrides?.long_leverage ?? account.long_leverage ?? data?.long_leverage ?? channel?.defaults.long_leverage ?? null,
    overrides?.short_leverage ?? account.short_leverage ?? data?.short_leverage ?? channel?.defaults.short_leverage ?? null,
    showShort,
  )
  const preview = data && { ...data, ...symbols?.patch }
  const forbidden = preview?.forbidden_symbols
  const risk = preview?.risk_symbols
  useEffect(() => {
    onControlsChange((forbidden?.length || risk?.length) ? {
      accountId: id, channel: account.trade_channel, forbidden_symbols: forbidden ?? [], risk_symbols: risk ?? [],
    } : null)
  }, [id, account.trade_channel, forbidden, risk, onControlsChange])
  return <div className="min-w-0 px-1.5">
    <fieldset key={revision} disabled={disabled || saveState.saving} className="flex min-w-0 flex-wrap items-center gap-x-6 gap-y-1.5 text-[14px]">
      <AccountLeveragePopover accountId={id} account={data} channel={descriptor} value={leverage} onTrialChange={apply} />
      {<AccountSymbolsPopover accountId={id} account={data} loading={loading}
        onTrialChange={onSymbolsChange} retainDraft={!!symbols}
        text={preview ? describeSymbolControl(preview.forbidden_symbols, preview.risk_symbols) : null} />}
      {(leverageDraft || symbols) && <div className="ml-auto flex items-center gap-1">
        <button type="button" className={textAction} disabled={symbols?.editing || leverageDraft?.invalid}
          onClick={() => void save()}>{saveState.saving ? '保存中…' : '保存到账户'}</button>
        <button type="button" className={textAction} onClick={reset}>还原</button>
      </div>}
    </fieldset>
    <ErrorNotice title="账户配置保存失败" intent="mutation" error={saveState.error} variant="compact" />
    <ErrorNotice title="账户配置加载失败" intent="read" error={error} variant="compact" onRetry={refresh} />
  </div>
}

/** 页面只显示当前账户；全部候选收在有搜索和滚动上限的选择浮层中。 */
export function PortfolioTrialAccounts({ accounts, accountId, portfolioId, onSelect, onLeverageChange, onControlsChange, disabled, leverageEditing = false, simulationChannels = [], simulationChannel, simulationAccount = null, onSimulationSelect }: {
  accounts: AccountDashboardItem[]
  accountId: number | null
  portfolioId: number
  onSelect: (id: number | null) => void
  onControlsChange: (controls: TrialSymbolControls | null) => void
  onLeverageChange: (id: number | null, overrides: TrialLeverageOverrides | null, invalid: boolean) => void
  disabled: boolean
  leverageEditing?: boolean
  simulationChannels?: ChannelCapability[]
  simulationChannel?: ChannelCapability
  simulationAccount?: SimulationAccount | null
  onSimulationSelect?: (channel: string) => void
}) {
  const [symbols, setSymbols] = useState<SymbolDraft | null>(null)
  useEffect(() => setSymbols(null), [accountId])
  const [configOpen, setConfigOpen] = useState(false)
  const saveSimulation = useSimulationAccounts((state) => state.save)
  const selected = accounts.find((account) => account.account_id === accountId)
  const usesTrading = Boolean(selected)
  const channels = useChannelCatalogStore((state) => state.channels)
  useAccountSummaries(accounts.map(account => account.account_id))
  const frames = useLiveConnection((state) => state.frames)
  const synced = useLiveConnection((state) => state.connected)
  const feedback = useConnectionFeedback(accountId ?? -1)
  const error = useDomainStore((state) => state.accountsError)
  const loaded = useDomainStore((state) => state.accounts !== null)
  const refresh = useDomainStore((state) => state.refreshAccounts)
  const options = [
    ...accounts.map((account) => {
      const channel = channels?.find((item) => item.channel === account.trade_channel)
      const signal = account.trade_channel === SIGNAL_CHANNEL
      const showShort = signal
        ? portfolioMarketDescriptor(channels ?? [], account.market)?.ui.show_short_leverage ?? false
        : channel?.ui.show_short_leverage ?? true
      const defaults = signal ? channel?.defaults : undefined
      const leverage = describeLeverage(
        account.long_leverage ?? defaults?.long_leverage ?? null,
        account.short_leverage ?? defaults?.short_leverage ?? null,
        showShort,
      )
      return {
        value: account.account_id,
        label: `${account.name} · ${leverage}`,
        groupLabel: '账户',
        hint: `${synced && frames[account.account_id] ? connectionLabel(frames[account.account_id]) : '状态待确认'}${account.portfolio_id === portfolioId ? ' · 跟随本组合' : ''}`,
      }
    }),
    ...simulationChannels.map((channel) => ({ value: `simulation:${channel.channel}`, label: `模拟 · ${channel.label}`, groupLabel: '模拟' })),
  ]
  return <section aria-label="试跑账户" className="@container min-w-0">
    <div className="flex min-w-0 flex-wrap items-center gap-2">
      <div className="flex min-w-0 flex-1 items-center gap-1.5">
        <Select<number | string> value={selected?.account_id ?? `simulation:${simulationChannel?.channel ?? ''}`} options={options}
          onChange={(value) => typeof value === 'number' ? onSelect(value) : onSimulationSelect?.(value.slice('simulation:'.length))} searchable disabled={disabled || leverageEditing || !!symbols}
          ariaLabel="试跑账户" appearance="inline" className="min-w-0 max-w-full px-1.5 py-1 text-[14px]"
          selectedValue={<OverflowText text={selected?.name ?? (simulationChannel ? `模拟 · ${simulationChannel.label}` : '正在加载模拟账户…')} />} />
        {selected && <Chip className="hidden max-w-48 shrink-0 @min-[330px]:inline"><OverflowText text={channelLabel(selected.trade_channel, '')} /></Chip>}
      </div>
      {selected && usesTrading && <fieldset disabled={disabled} className="ml-auto shrink-0">
        <AccountConnectionStatus accountId={selected.account_id} />
      </fieldset>}
      {!selected && simulationChannel && simulationAccount && <button type="button" disabled={disabled} className={`${textAction} ml-auto inline-flex shrink-0 items-center gap-1.5`} onClick={() => setConfigOpen(true)}><Settings size={14} aria-hidden />配置</button>}
    </div>
    {selected ? <div className="mt-2 flex min-w-0 items-start">
      <TrialAccountConfig onControlsChange={onControlsChange} symbols={symbols} onSymbolsChange={setSymbols} key={selected.account_id} account={selected} disabled={disabled} onLeverageChange={onLeverageChange} />
    </div> : simulationChannel && simulationAccount && <div className="mt-1 flex min-h-8 flex-wrap items-center gap-2 px-1.5 text-xs text-ink-3">
      <span className="tabular-nums">权益 {simulationAccount.account.total_asset.toLocaleString()} {simulationAccount.account.currency} · 持仓 {simulationAccount.account.positions.length} · 行情 {simulationAccount.quotes.length}</span>
    </div>}
    {configOpen && simulationChannel && simulationAccount && <SimulationAccountModal channel={simulationChannel} value={simulationAccount}
      sources={simulationChannel.independent_market_data ? accounts.filter((account) => !account.archived_at && account.trade_channel === simulationChannel.channel) : []}
      onSave={(value) => saveSimulation(simulationChannel.channel, value)} onClose={() => setConfigOpen(false)} />}
    <ErrorNotice title="账户列表加载失败" intent="read" error={error} hasData={loaded} variant="compact" onRetry={refresh} />
    <ErrorNotice title="连接操作失败" intent="mutation" error={selected ? feedback.error : null} contextKey={accountId ?? 'sample'} variant="compact" networkFeedback="global-only" />
  </section>
}
