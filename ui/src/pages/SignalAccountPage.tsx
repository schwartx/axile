import { useCallback, useState } from 'react'
import { useViewTransitionState } from 'react-router'
import { Card, Chip } from '@/components/ui/Card'
import { NotificationIndicator } from '@/features/account/NotificationIndicator'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Link, useNavigate } from '@/components/ui/nav'
import { AccountOverviewConfigButton, AccountOverviewEquity, AccountOverviewIdentity, AccountOverviewPortfolio } from '@/features/account/AccountOverviewHero'
import { AssetRefreshFeedback } from '@/features/account/AssetRefreshFeedback'
import { describeLeverage } from '@/features/account/configSummary'
import { HoldingsComparison } from '@/features/account/HoldingsComparison'
import { signalHoldingPreviewRows } from '@/features/account/holdingDetailModel'
import { formatBeijingTimestamp, formatObservedAt, formatPlannedAt, formatRecentExecution } from '@/lib/scheduleTime'
import { portfolioMarketDescriptor } from '@/features/portfolio/portfolioMarkets'
import { describeCron } from '@/features/setup/cron'
import { TimerQuickModal } from '@/features/setup/TimerQuickModal'
import { getSignalConfig, getSignalRecords } from '@/features/signal/signalApi'
import { SignalPnl } from '@/features/signal/SignalPnl'
import { SignalOrderInstructions, SignalRecordList, SignalTargets, signalResultLabel } from '@/features/signal/SignalRecordList'
import { deleteAccount, getAccount, getAccountAssetSnapshots, getAccountTargetSnapshot, getNextRun, refreshAccountAssets, refreshAccountTargetSnapshot, runAccountSignal, updateAccount } from '@/lib/api/accounts'
import { currentEquity } from '@/features/dashboard/performance'
import { usePolling } from '@/lib/hooks/usePolling'
import { useTargetSnapshot } from '@/lib/hooks/useTargetSnapshot'
import { useChannelCatalogStore, useChannelDescriptor } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'
import { useToastStore } from '@/stores/ui'
import { AccountActions } from '@/features/account/AccountActions'
import { ArchiveAction } from '@/features/account/ArchiveAction'
import { CopyAccountDialog } from '@/features/account/CopyAccountDialog'
import { AccountBasicDialog } from '@/features/account/AccountBasicDialog'
import { AccountLeverageDialog } from '@/features/account/AccountLeverageDialog'
import { RuntimeSyncStatus } from '@/features/account/RuntimeSyncStatus'
import { runtimeSyncMessage, useAccountRuntimeSync } from '@/features/account/useAccountRuntimeSync'
import type { AccountDashboardItem } from '@/types/api'

export function SignalAccountDetail({ item }: { item: AccountDashboardItem }) {
  const id = item.account_id
  const navigate = useNavigate()
  const toast = useToastStore((state) => state.toast)
  const settingsTo = `/accounts/${id}/edit`
  const enteringOverview = useViewTransitionState(`/accounts/${id}`)
  const account = usePolling(useCallback((signal: AbortSignal) => getAccount(id, signal), [id]),
    { queryKey: `signal-account:${id}`, intervalMs: 15000 })
  const runtime = useAccountRuntimeSync(id)
  const targets = useTargetSnapshot(
    useCallback((signal: AbortSignal) => getAccountTargetSnapshot(id, signal), [id]),
    useCallback(() => refreshAccountTargetSnapshot(id), [id]),
    `signal-targets:${id}:${item.portfolio_id}`,
    item.portfolio_id != null,
    15000,
  )
  const assets = usePolling(useCallback((signal: AbortSignal) => getAccountAssetSnapshots(id, { limit: 1 }, signal), [id]),
    { queryKey: `signal-assets:${id}`, intervalMs: 15000 })
  const records = usePolling(useCallback((signal: AbortSignal) => getSignalRecords(id, { limit: 6, include_daily_pnl: false }, signal), [id]),
    { queryKey: `recent-signals:${id}`, intervalMs: 15000 })
  const scheduledSignal = usePolling(useCallback((signal: AbortSignal) => getSignalRecords(id, {
    limit: 1, trigger_source: 'scheduler', include_daily_pnl: false,
  }, signal), [id]), { queryKey: `latest-scheduled-signal:${id}`, intervalMs: 15000 })
  const assetSource = assets.data?.data[0]?.assets.source
  const storedFollow = assetSource === 'signal_follow' || assetSource === 'signal_opening'
  const signalConfig = usePolling(useCallback((signal: AbortSignal) => getSignalConfig(id, signal), [id]),
    { queryKey: `signal-overview-config:${id}`, intervalMs: 15000 })
  const nextRun = usePolling(useCallback((signal: AbortSignal) => getNextRun(id, signal), [id]),
    { queryKey: `account:${id}:next-run`, intervalMs: 30000, enabled: item.is_scheduled })
  const refreshAccounts = useDomainStore((state) => state.refreshAccounts)
  const [editing, setEditing] = useState<'basic' | 'leverage' | 'copy' | 'timer' | null>(null)
  const closeSettings = () => setEditing(null)
  const refreshSettings = () => {
    closeSettings()
    void account.refresh()
    void refreshAccounts()
  }
  const signalChannel = useChannelDescriptor(item.trade_channel)
  const portfolioName = useDomainStore((state) => state.portfolios?.find((p) => p.id === item.portfolio_id)?.name)
  const channels = useChannelCatalogStore((state) => state.channels)
  const isStarted = account.data?.is_started ?? item.is_started
  type Action = 'assets' | 'signal' | 'toggle' | 'delete'
  const [busy, setBusy] = useState<Action | null>(null)
  const actionBusy = busy !== null || targets.recalculating
  const [error, setError] = useState<{ action: Action; cause: Error } | null>(null)
  const act = async (action: Action) => {
    if (actionBusy) return
    setBusy(action)
    setError(null)
    try {
      if (action === 'assets') {
        await refreshAccountAssets(id)
        await Promise.all([assets.refresh(), refreshAccounts()])
      } else if (action === 'signal') {
        const result = await runAccountSignal(id)
        await Promise.all([targets.reloadSnapshot(), assets.refresh(), records.refresh(), account.refresh(), refreshAccounts()])
        toast(result.message)
      } else if (action === 'toggle') {
        runtime.invalidate()
        const updated = await updateAccount(id, { is_started: !isStarted })
        runtime.acceptSaved(updated.runtime_sync)
        await Promise.all([account.refresh(), nextRun.refresh(), refreshAccounts()])
        toast(updated.runtime_sync?.status === 'synchronized'
          ? updated.is_started ? '已启动' : '已暂停'
          : runtimeSyncMessage(updated.runtime_sync))
      } else {
        await deleteAccount(id)
        await refreshAccounts()
        toast('账户已删除')
        navigate('/')
      }
    } catch (cause) {
      setError({ action, cause: cause instanceof Error ? cause : new Error(String(cause)) })
      if (action === 'toggle') void runtime.refresh()
    } finally {
      setBusy(null)
    }
  }

  const latest = assets.data?.data[0]
  const latestExtra = latest?.assets.extra
  const config = signalConfig.data?.account_config
  const useManual = storedFollow && config != null && !config.follow_target
  const following = storedFollow && !useManual
  const positions = useManual ? config.manual_assets?.positions ?? undefined
    : latestExtra != null && typeof latestExtra === 'object' && 'positions_known' in latestExtra && latestExtra.positions_known === true
      ? latest?.assets.positions ?? [] : undefined
  const positionsKnown = positions !== undefined
  const equity = latest?.assets.total_asset ?? currentEquity(item)
  const currency = latest?.assets.currency ?? item.currency
  const availableCash = latest?.assets.available_cash
  const snapshot = targets.data?.calculated_at ? targets.data : null
  const quantities = snapshot?.quantities ?? null
  const holdings = signalHoldingPreviewRows(positions, equity ?? 0, quantities)
  const currentHoldings = holdings.filter(row => !row.targetOnly)
  const holdingsCount = new Set(currentHoldings.map(row => row.symbol)).size
  const totalWeight = positionsKnown && !useManual && equity != null && equity > 0
    && currentHoldings.every(row => row.weight != null)
    ? currentHoldings.reduce((sum, row) => sum + Math.abs(row.weight ?? 0), 0)
    : null
  const pnl = !latest || latest.created_at === item.asset_observed_at ? item.signal_daily_pnl : null
  const targetCount = quantities ? Object.values(quantities).filter((quantity) => quantity !== 0).length : null
  const market = portfolioMarketDescriptor(channels ?? [], item.market)
  const schedule = market?.schedule
  const cron = account.data?.cron_expr
  const rhythm = cron && schedule ? describeCron(schedule.kind, cron, schedule.night, account.data?.channel_options.gm) : null
  const supplement = account.data?.supplement
  const next = item.is_scheduled ? nextRun.data?.next_execution_times[0] : null
  const notification = account.data?.notification_state
  const lastPushed = notification?.last_success_at
  const latestSignal = records.data?.items[0]
  const latestScheduled = scheduledSignal.data?.items[0]
  const longLeverage = account.data?.long_leverage ?? item.long_leverage
  const shortLeverage = account.data?.short_leverage ?? item.short_leverage

  return <>
    <RuntimeSyncStatus runtime={runtime} disabled={actionBusy} accountId={id} />
    <Card className="p-3">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <AccountOverviewIdentity item={item} nameTransition={enteringOverview} />
        {config && <Link to={`${settingsTo}/assets`} title="设置资金与持仓"
          className="inline-flex rounded-chip hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
          <Chip>{config.follow_target ? '跟随目标' : '手动调仓'}</Chip>
        </Link>}
        {!isStarted && <Chip>已暂停</Chip>}
        <AccountActions signal signalFollow={config?.follow_target} name={item.name} isStarted={isStarted} running={busy === 'signal'}
          runDisabledReason={item.portfolio_id == null ? '绑定组合后可执行'
            : !config ? signalConfig.error ? '账户配置暂不可用' : '正在读取账户配置'
              : actionBusy && busy !== 'signal' ? '当前操作结束后可执行' : undefined}
          toggling={actionBusy}
          archiveAction={(className) => <ArchiveAction kind="account" id={id} name={item.name} className={className}
            onChanged={async () => { await refreshAccounts(); await account.refresh() }} />}
          onExec={() => void act('signal')} onToggleStarted={() => void act('toggle')}
          onEdit={() => setEditing('basic')} onCopy={() => setEditing('copy')} onDelete={() => void act('delete')} />
      </div>
      {item.remark && <p className="my-2 break-words text-[14px] text-ink-2">{item.remark}</p>}
      <AccountOverviewPortfolio portfolioId={item.portfolio_id} portfolioName={portfolioName ?? null}
        editTo={`${settingsTo}/portfolio`} showBindAction />
      <div className="mt-2">
        <AccountOverviewEquity accountId={id} equity={equity} currency={currency}
          observedAt={latest?.created_at ?? item.asset_observed_at}
          refreshing={busy === 'assets'}
          refreshDisabledReason={actionBusy && busy !== 'assets' ? '当前操作结束后可刷新资产' : undefined}
          onRefresh={() => void act('assets')}
          feedback={<AssetRefreshFeedback accountId={id} manualError={error?.action === 'assets' ? error.cause : null} automaticError={null} />}
          summary={<>
            {typeof availableCash === 'number' && <span className="num text-[14.5px] text-ink-2">
              可用资金 {availableCash.toLocaleString('zh-CN', { maximumFractionDigits: 2 })}
            </span>}
            {following && item.market === 'A股' && <span className="text-[13px]"><SignalPnl pnl={pnl} /></span>}
          </>}
        />
      </div>
      <div className="mt-1.5 flex min-h-6 min-w-0 flex-wrap items-center gap-x-4 gap-y-1 text-[13px] text-ink-3">
        {latestSignal ? <>
          <time dateTime={latestSignal.created_at}>上次 {formatRecentExecution(latestSignal.created_at)}</time>
          <Link to={`/accounts/${id}/signals`}
            className={`text-[14px] font-semibold tracking-tight hover:underline ${latestSignal.status === 'FAILED' ? 'text-warn' : 'text-ink-1'}`}>
            {signalResultLabel(latestSignal)} →
          </Link>
        </> : records.data && '尚无信号'}
      </div>
      {(longLeverage != null || shortLeverage != null || account.data) && (
        <div className="mt-2 flex items-center gap-2 border-t border-line pt-2 text-[14px]">
          {(longLeverage != null || shortLeverage != null) && (
            <AccountOverviewConfigButton label="杠杆" title="编辑杠杆"
              value={describeLeverage(longLeverage ?? null, shortLeverage ?? null, market?.ui.show_short_leverage ?? false)}
              disabled={!account.data || !signalChannel || !market} onClick={() => setEditing('leverage')} />
          )}
          {account.data && <div className="ml-auto flex items-center">
            <NotificationIndicator account={account.data} />
          </div>}
        </div>
      )}
      <ErrorNotice title="账户操作失败" intent="mutation" error={error?.action !== 'assets' ? error?.cause : null} />
    </Card>

    <CopyAccountDialog accountId={id} name={item.name} isStarted={isStarted} isBusy={actionBusy}
      open={editing === 'copy'} onClose={closeSettings} />
    {editing === 'basic' && <AccountBasicDialog accountId={id} name={item.name} remark={item.remark}
      onClose={closeSettings} onSaved={refreshSettings} />}
    {editing === 'leverage' && account.data && signalChannel && market && <AccountLeverageDialog
      accountId={id} account={account.data} channel={{ ...signalChannel, ui: market.ui }}
      onClose={closeSettings} onSaved={refreshSettings}
    />}

    <div className="mt-4 grid grid-cols-1 gap-4 md:grid-cols-3">
      <Card className="min-w-0 px-6 py-4 md:col-span-2">
        <HoldingsComparison
          compact
          observation={snapshot?.calculated_at && <time dateTime={snapshot.calculated_at}
            title={formatBeijingTimestamp(snapshot.calculated_at)} className="text-[13px] text-ink-3">
            目标计算于 {formatObservedAt(snapshot.calculated_at)}
          </time>}
          actions={item.portfolio_id != null && <button type="button" disabled={actionBusy}
            className="cursor-pointer text-[13.5px] font-semibold text-accent enabled:hover:underline disabled:cursor-default disabled:opacity-50"
            onClick={() => void targets.recalculate()}>
            {targets.recalculating ? '计算中…' : '计算目标'}
          </button>}
          summary={<div className="flex max-h-44 flex-col text-[14px] text-ink-2">
            <div className="flex shrink-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-[13px]">
              <p>{item.portfolio_id == null ? '绑定组合后可计算目标'
                : targetCount != null ? <>目标持仓 <strong className="num text-ink-1">{targetCount}</strong> 品种</>
                  : targets.loading ? '正在读取目标' : targets.error ? '目标暂不可用' : snapshot ? '数量待换算' : '尚未计算目标'}</p>
              <p className="text-ink-3">{positions === undefined
                ? latest ? '未提供实际持仓' : assets.loading ? '正在读取持仓' : assets.error ? '实际持仓暂不可用' : '尚未查询实际持仓'
                : following || holdingsCount ? <>{following ? '信号持仓' : '实际持仓'} <strong className="num text-ink-1">{holdingsCount}</strong> 品种</> : '当前空仓'}</p>
              {totalWeight != null && <p className="text-ink-3">总仓位 <strong className="num text-ink-1">{totalWeight.toFixed(2)}%</strong></p>}
            </div>
            {latestSignal?.status === 'SUCCEEDED' && <SignalOrderInstructions record={latestSignal} />}
          </div>}
          table={holdings.length > 0 ? {
            holdings,
            observed: positionsKnown,
            quantityMode: true,
            showAvailableVolume: false,
            showWeight: !useManual && currentHoldings.some(row => row.weight != null),
            currency,
            quantityLabel: market?.units.quantity_label,
            positionValueLabel: holdings.some(row => row.value != null) ? '市值' : undefined,
          } : undefined}
        />
        <ErrorNotice intent="mutation" title="目标计算失败" error={targets.recalculateError} />
        <ErrorNotice intent="read" title="目标快照读取失败" error={targets.error} hasData={snapshot != null} onRetry={targets.reloadSnapshot} />
        <ErrorNotice intent="read" title="资产快照读取失败" error={assets.error} hasData={latest != null} onRetry={assets.refresh} />
      </Card>

      <Card className="min-w-0 px-6 py-4">
        <div className="mb-3 flex items-center justify-between gap-2">
          <h3 className="text-[14px] font-semibold text-ink-2">自动执行</h3>
          <button type="button" onClick={() => setEditing('timer')} disabled={!account.data || !market}
            className="cursor-pointer text-[13.5px] font-semibold text-accent enabled:hover:underline disabled:cursor-default disabled:text-ink-3">
            调整
          </button>
        </div>
        <dl className="divide-y divide-line border-t border-line text-[15px]">
          <div className="flex justify-between gap-3 py-1.5">
            <dt className="shrink-0 text-ink-2">下次计算</dt>
            <dd className="text-right font-medium">{next
              ? <time dateTime={next} title={formatBeijingTimestamp(next)}>{formatPlannedAt(next)}</time>
              : nextRun.loading && item.is_scheduled ? '读取中…'
                : nextRun.error && item.is_scheduled ? '—' : cron && !item.is_started ? '已暂停' : '尚未排程'}</dd>
          </div>
          <div className="flex justify-between gap-3 py-1.5">
            <dt className="shrink-0 text-ink-2">节奏</dt>
            <dd className="min-w-0 text-right font-medium">{cron ? rhythm ?? '自定义节奏' : account.loading ? '读取中…' : account.error ? '—' : '未设置'}
              {cron && supplement && ` · 补发 ${supplement.count} 次`}</dd>
          </div>
          <div className="flex justify-between gap-3 py-1.5">
            <dt className="shrink-0 text-ink-2">最近推送</dt>
            <dd className="min-w-0 text-right font-medium">
              {notification?.last_attempt_ok === false
                ? <span className="break-words text-warn">{notification.last_attempt_error || '上次推送失败'}</span>
                : lastPushed ? <time dateTime={lastPushed} title={formatBeijingTimestamp(lastPushed)}>{formatObservedAt(lastPushed)}</time>
                  : account.loading ? '读取中…' : account.error ? '—' : '暂无推送'}
            </dd>
          </div>
        </dl>
        {latestScheduled && <section className="mt-3 space-y-2 border-t border-line pt-3 text-sm">
          <div className="flex flex-wrap items-baseline justify-between gap-x-2">
            <h4 className="font-semibold text-ink-2">最近定时信号</h4>
            {latestScheduled.scheduled_at && <time className="num text-xs text-ink-3" dateTime={latestScheduled.scheduled_at}
              title={formatBeijingTimestamp(latestScheduled.scheduled_at)}>
              {formatObservedAt(latestScheduled.scheduled_at)}
            </time>}
          </div>
          {latestScheduled.status === 'SUCCEEDED' ? <SignalTargets record={latestScheduled} />
            : <p className="break-words text-warn">{latestScheduled.error ?? '信号生成失败'}</p>}
        </section>}
        <ErrorNotice title="最近定时信号读取失败" intent="read" error={scheduledSignal.error}
          hasData={latestScheduled != null} onRetry={scheduledSignal.refresh} />
        <ErrorNotice title="账户读取失败" intent="read" error={account.error} hasData={account.data != null} onRetry={account.refresh} />
        <ErrorNotice title="定时计划读取失败" intent="read" error={item.is_scheduled ? nextRun.error : null} hasData={nextRun.data != null} onRetry={nextRun.refresh} />
      </Card>
    </div>
    <section className="mt-6">
      <div className="mx-0.5 mb-3 flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-xs font-semibold tracking-wide text-ink-3">近期信号</h2>
        <Link to={`/accounts/${id}/signals`} className="text-[13.5px] font-semibold text-accent hover:underline">
          完整信号记录 →
        </Link>
      </div>
      <Card className="overflow-hidden"><SignalRecordList poll={records} compact /></Card>
    </section>
    {market && account.data && <TimerQuickModal open={editing === 'timer'} accountId={id} accountName={item.name}
      tradeChannel={item.trade_channel} scheduleChannel={market.channel} isStarted={isStarted}
      cronExpr={cron ?? ''} supplement={supplement} channelOptions={account.data.channel_options} onClose={closeSettings}
      onSaved={(updated) => {
        runtime.acceptSaved(updated.runtime_sync)
        void account.refresh()
        void nextRun.refresh()
        void refreshAccounts()
      }} />}
  </>
}
