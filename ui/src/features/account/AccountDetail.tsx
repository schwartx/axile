import { AccountSymbolsPopover } from '@/features/account/AccountSymbolsDialog'
import { AccountLeveragePopover } from '@/features/account/AccountLeveragePopover'
import { useAccountSettingsLink, useOpenAccountSettings } from '@/features/account/useAccountSettingsLink'
import { subscribeAccountSettingsSave } from '@/features/account/accountSettingsNavigation'
import { AccountOverviewConfigButton, AccountOverviewEquity, AccountOverviewPortfolio } from '@/features/account/AccountOverviewHero'
import { ArchiveAction } from '@/features/account/ArchiveAction'
import { algorithmScheduleSummary } from '@/features/account/algorithmSchedule'
import { shanghaiLabel } from '@/features/history/costs'
import { useAccountConnection } from '@/stores/liveConnection'
import { holdingObservation } from '@/features/account/equityStream'
import { Exposure } from '@/features/account/EstimatedHoldings'
import { displayedEquity, useEquityEstimate } from '@/features/account/useEquityEstimate'
import { useConnectedAssets } from '@/features/account/useConnectedAssets'
import { RuntimeSyncStatus } from '@/features/account/RuntimeSyncStatus'
import { AssetRefreshFeedback } from '@/features/account/AssetRefreshFeedback'
import { AssetRefreshStatus } from '@/features/account/AssetRefreshStatus'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { AccountConnectionContext } from '@/lib/accountConnection'
import { runtimeSyncMessage, useAccountRuntimeSync } from '@/features/account/useAccountRuntimeSync'
import { AccountControlSummary } from '@/features/account/ControlMonitor'
import { CurrentOrdersButton, CurrentOrdersDialog } from '@/features/account/CurrentOrders'
import { useCurrentOrders } from '@/features/account/useCurrentOrders'
import { HoldingsComparison } from '@/features/account/HoldingsComparison'
import { HoldingDetailDialog } from '@/features/account/HoldingDetailDialog'
import { settlementSymbols } from '@/features/account/positionRecordsModel'
import { holdingPreviewRows } from '@/features/account/holdingDetailModel'
import { NotificationIndicator } from '@/features/account/NotificationIndicator'
import { executionOutcome } from '@/features/account/executionOutcome'
import { formatRecentExecution } from '@/lib/scheduleTime'
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { ChevronRight, Hash, Video, VideoOff } from 'lucide-react'
import { PerformanceStatus, TodayPnl } from '@/features/dashboard/PerformanceStatus'
import { Link, useNavigate } from '@/components/ui/nav'
import { Card, Chip } from '@/components/ui/Card'
import { DriftBar } from '@/components/viz/DriftBar'
import { PerformanceCurveLink } from '@/features/history/PerformanceCurveLink'
import { InkRewrite } from '@/components/ui/InkRewrite'
import { OverflowText } from '@/components/ui/OverflowText'
import { Tooltip } from '@/components/ui/Tooltip'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import { Skeleton, SkeletonGroup } from '@/components/ui/Skeleton'
import { AccountActions } from '@/features/account/AccountActions'
import { CopyAccountDialog } from '@/features/account/CopyAccountDialog'
import { useExecutionRunner } from '@/features/account/useExecutionRunner'
import { useTerminateAction } from '@/features/account/useTerminateAction'
import { buildRecentActivity, recentRowText } from '@/features/account/recent'
import { useServiceDisconnected } from '@/lib/errorPresentation'
import { closedComparisonText, rebalanceHeadline, rebalanceTurnover } from '@/features/account/holdingPreview'
import { AutomaticExecutionCard } from '@/features/account/AutomaticExecutionCard'
import { ScheduleSummary } from '@/features/account/ScheduleTimeline'
import {
  INTEGRITY_ICON,
  INTEGRITY_TEXT_CLASS,
  positionValueLabelOf,
  STATUS_TEXT_CLASS,
} from '@/features/dashboard/display'
import { isExecutingStatus, phaseLabel, runVerb } from '@/features/dashboard/execProgress'
import { executionJustSettled, useRunning } from '@/stores/liveExec'
import { useDomainStore } from '@/stores/domain'
import { algorithmRefOf, describeAlgorithmRef } from '@/features/setup/algorithms'
import { algorithmCatalog } from '@/features/setup/algorithmCatalog'
import { selectAlgorithmTransitionSlot, readAlgorithmAccountPreview, writeAlgorithmAccountPreview } from '@/features/account/algorithmNameTransition'
import {
  describeLeverage,
  describeSymbolControl,
  readAccountConfigSummary,
  writeAccountConfigSummary,
} from '@/features/account/configSummary'
import {
  getAccount,
  getAccountAssetSnapshots,
  getAccountActivity,
  getAccountRebalancePlan,
  getAccountTargetSnapshot,
  getNextRun,
  refreshAccountTargetSnapshot,
  refreshAccountAssets,
  updateAccount,
  deleteAccount,
} from '@/lib/api/accounts'
import { usePolling } from '@/lib/hooks/usePolling'
import { useTargetSnapshot } from '@/lib/hooks/useTargetSnapshot'
import { stateVerdict, gateOf, observedTotalAsset, rebalancePlanOfServer, formatMoney, type StatusLevel } from '@/lib/derive'
import { shortErrorReason } from '@/lib/errorInfo'
import { displayCurrencyUnit, fmtMoney } from '@/lib/format'
import { describeCron } from '@/features/setup/cron'
import { useToastStore } from '@/stores/ui'
import { useChannelDescriptor } from '@/stores/channels'
import type { Account, AccountDashboardItem } from '@/types/api'
import { TargetSnapshotControl } from '@/features/portfolio/TargetSnapshotControl'
import { portfolioTargetSummary } from '@/features/portfolio/portfolioCardSummary'

interface AccountDetailProps {
  accountId: number
  /** 若来自仪表盘可直接传入聚合项，省一次请求；否则组件自取。 */
  item: AccountDashboardItem
  /** 仪表盘数据刷新回调（执行/启停后触发）。 */
  onDashboardRefresh?: () => void
}

export function AccountDetail({
  accountId,
  item,
  onDashboardRefresh,
}: AccountDetailProps) {
  const openSettings = useOpenAccountSettings(accountId)
  const settingsLink = useAccountSettingsLink()
  const openAlgorithm = (slot: 'trade' | 'empty') => {
    selectAlgorithmTransitionSlot(accountId, slot)
    openSettings('algorithm')
  }
  const disconnected = useServiceDisconnected()
  const accountEvidence = [{ label: '账户', value: `${item.name} (#${accountId})` }]
  const navigate = useNavigate()
  const toast = useToastStore((s) => s.toast)
  const runtime = useAccountRuntimeSync(accountId)
  const [toggleError, setToggleError] = useState<Error | null>(null)
  const [assetRefreshError, setAssetRefreshError] = useState<Error | null>(null)
  const [toggling, setToggling] = useState(false)
  const togglingRef = useRef(false)
  const toggleGeneration = useRef(0)
  const assetRefreshRequest = useRef({ generation: 0, busy: false })
  useEffect(() => {
    const assetRequest = assetRefreshRequest.current
    setToggleError(null); setAssetRefreshError(null); setRefreshingAssets(false); setStartedOverride(null); setToggling(false)
    togglingRef.current = false
    assetRequest.busy = false
    return () => { toggleGeneration.current += 1; assetRequest.generation += 1 }
  }, [accountId])
  const [refreshingAssets, setRefreshingAssets] = useState(false)
  const [savedConfig, setSavedConfig] = useState<{ account: Account; time: number } | null>(null)
  const [copyOpen, setCopyOpen] = useState(false)
  // 启停乐观态：确认后立刻翻转，驱动按钮/状态句日记式换字；与 item 对齐后清除。
  const [startedOverride, setStartedOverride] = useState<boolean | null>(null)
  const channelDescriptor = useChannelDescriptor(item.trade_channel)
  const [holdingSelection, setHoldingSelection] = useState<{ accountId: number; symbol: string; keyboardOpened: boolean } | null>(null)
  const selectedSymbol = holdingSelection?.accountId === accountId ? holdingSelection.symbol : null
  const currentOrders = useCurrentOrders(accountId, () => {
    void refreshAssetSnapshots()
    void refreshComparison()
    onDashboardRefresh?.()
  })
  const channelSchedule = channelDescriptor?.schedule
  const scheduleKind = channelSchedule?.kind
  // 组合名：领域 store 已在应用根加载（PortfolioLite 带 name），取名不增请求；未加载/找不到退回 #id。
  const portfolios = useDomainStore((s) => s.portfolios)

  const isStarted = startedOverride ?? item.is_started
  useEffect(() => {
    if (startedOverride != null && item.is_started === startedOverride) {
      setStartedOverride(null)
    }
  }, [item.is_started, startedOverride])

  const account = usePolling(useCallback((s: AbortSignal) => getAccount(accountId, s), [accountId]), {
    queryKey: `account:${accountId}`,
    intervalMs: 15000,
  })
  const RECENT_LIMIT = 50
  const [compactEquity, setCompactEquity] = useState(true)
  const activity = usePolling(
    useCallback((s: AbortSignal) => getAccountActivity(accountId, { limit: RECENT_LIMIT }, s), [accountId]),
    { queryKey: `account:${accountId}:activity:${RECENT_LIMIT}`, intervalMs: 10000 },
  )
  const nextRun = usePolling(useCallback((s: AbortSignal) => getNextRun(accountId, s), [accountId]), {
    queryKey: `account:${accountId}:next-run`,
    intervalMs: 30000,
  })
  const assetSnapshots = usePolling(
    useCallback((s: AbortSignal) => getAccountAssetSnapshots(accountId, { limit: 1 }, s), [accountId]),
    { queryKey: `account:${accountId}:asset-snapshots:1`, intervalMs: 10000 },
  )
  const assetSnapshotId = assetSnapshots.data?.data[0]?.id
  const observeAssetSnapshot = currentOrders.observeAssetSnapshot
  useEffect(() => {
    if (assetSnapshotId != null) observeAssetSnapshot(assetSnapshotId)
  }, [assetSnapshotId, observeAssetSnapshot])

  const portfolioId = account.data?.portfolio_id ?? item.portfolio_id ?? null
  // 目标改取账户级「执行器口径」权重（后端已叠加杠杆与精度），与含杠杆的真实持仓同尺。
  const weights = useTargetSnapshot(
    useCallback((s: AbortSignal) => getAccountTargetSnapshot(accountId, s), [accountId]),
    useCallback(() => refreshAccountTargetSnapshot(accountId), [accountId]),
    `account:${accountId}:target-snapshot`,
  )
  const comparison = usePolling(
    useCallback((s: AbortSignal) => getAccountRebalancePlan(accountId, s), [accountId]),
    { queryKey: `account:${accountId}:rebalance-plan`, intervalMs: 10000 },
  )

  const reloadTargetSnapshot = weights.reloadSnapshot
  const refreshComparison = comparison.refresh
  const refreshAccount = account.refresh
  const refreshActivity = activity.refresh
  const refreshAssetSnapshots = assetSnapshots.refresh
  // 执行终态时记录与资产快照已落库：立刻重读观测面，避免目标单飞、权益/持仓停在上一帧。
  const refreshObservedState = useCallback(() => {
    void refreshAccount()
    refreshActivity()
    void reloadTargetSnapshot()
    void refreshAssetSnapshots()
    void refreshComparison()
    onDashboardRefresh?.()
  }, [refreshAccount, refreshActivity, reloadTargetSnapshot, refreshAssetSnapshots, refreshComparison, onDashboardRefresh])
  const runner = useExecutionRunner(accountId, refreshObservedState)
  // 服务端真源的在途执行（SSE/轮询汇入 liveExec store）：任何来源发起的执行都可见。
  const live = useRunning(accountId)
  const previousLiveRef = useRef(live)
  useEffect(() => {
    if (executionJustSettled(previousLiveRef.current, live)) refreshObservedState()
    previousLiveRef.current = live
  }, [live, refreshObservedState])
  // 当前在途执行 id：优先服务端真源，退回本地 runner（首帧前）。用于「一行可点跳详情」。
  const runningExecId = live?.executionId ?? (runner.running ? runner.executionId : null)

  const recordList = activity.data?.data.flatMap((item) => item.kind === 'execution' ? [item.record] : []) ?? []
  const snapshot = assetSnapshots.data?.data[0]
  const latestAssets = snapshot?.assets
  const connection = useAccountConnection(accountId)
  const { estimate: frame, toggle, estimateEnabled, notice: estimateNotice } = useEquityEstimate(accountId, channelDescriptor, connection.status === 'ready', !!live || runner.running)
  const { estimate, live: liveHoldings, records, observedAt } = holdingObservation(frame, snapshot)
  const positions = estimate?.positions ?? records ?? []
  const positionsObserved = records != null
  const { equity, pnl, tradingDay } = displayedEquity(item, estimate)
  const holdingsCount = positionsObserved ? positions.length : null
  const comparisonLoading = comparison.data === null && comparison.loading
  const comparisonError = comparison.error
  const quantityComparison = comparison.data?.target_mode === 'quantity' ? comparison.data : null
  const quantityTarget = !!quantityComparison || (comparison.data?.off_symbol_count == null && weights.data?.target_mode === 'quantity')
  const showComparisonPanel = !comparisonLoading && (!!estimate || !!latestAssets || !!weights.data?.calculated_at)
  // 账户级偏离与逐品种动作均取服务端同一份可执行计划。
  const planStale = !!liveHoldings || (comparison.data?.observed_at != null && comparison.data.observed_at !== snapshot?.created_at)
  const plan = rebalancePlanOfServer(planStale ? null : comparison.data)
  const driftLevel: StatusLevel = plan.off > 0 ? 'warn' : 'ok'
  const driftHeadline =
    !quantityTarget && latestAssets && positions.some((position) => position.market_value == null)
      ? '暂无有效行情 · 偏离未计算'
      : rebalanceHeadline(comparison.data, holdingsCount)
  const targetCount = weights.data ? portfolioTargetSummary(weights.data).activeCount : 0
  const closedTargetCount = weights.data?.portfolio_closed_symbols?.length ?? 0
  const closedComparison = planStale ? null : closedComparisonText(comparison.data)
  const settled = settlementSymbols(positions)
  const currentHoldings = holdingPreviewRows(
    positions, estimate ? (estimate.equity ?? 0) : observedTotalAsset(latestAssets, item.total_asset),
    weights.data, positionsObserved, quantityComparison?.rows,
  )
  const state = stateVerdict({ ...item, is_started: isStarted, off_symbol_count: planStale ? null : item.off_symbol_count }, false)
  const gate = gateOf({ ...item, is_started: isStarted })
  // 执行态：服务端 live 优先，runner 仅首帧前乐观。queued ≠ 正在下单。
  const isBusy = !!(live || runner.running)
  // 终止动作 + 防连点：点后乐观进「终止中…」并禁用按钮，执行离开运行态即复位。
  const { terminating, terminate } = useTerminateAction(accountId, isBusy || !!account.data?.has_pending_supplement, () => { activity.refresh(); account.refresh() })
  const isExecuting = live != null && isExecutingStatus(live.status)
  const isTerminating = terminating || live?.status === 'terminating'
  const isActivelyExecuting = live?.status === 'running'
  const isQueued = isBusy && !isExecuting
  const runKind = live?.kind ?? (runner.kind === 'clear' ? 'clear' : 'rebalance')
  const pausedWhileExecuting = !isStarted && isActivelyExecuting && !isTerminating
  const activeExecutionName = runKind === 'clear_positions' || runKind === 'clear' ? '清仓' : '调仓'
  const pauseExecutionNotice = toggling
    ? `正在暂停自动执行，本次${activeExecutionName}仍在执行，仍可能下单和成交。`
    : runtime.data?.status === 'synchronized'
      ? `自动执行已暂停，本次${activeExecutionName}仍会继续，仍可能下单和成交。`
      : `暂停设置已保存，本次${activeExecutionName}仍在执行，仍可能下单和成交。`
  const latestRecord = recordList[0]
  const latestOutcome = latestRecord ? executionOutcome(latestRecord) : null
  const idleStatusTextClass = latestOutcome
    ? latestOutcome.warning ? 'text-warn' : 'text-ink-1'
    : gate.gate === 'paused' ? 'text-ink-3' : INTEGRITY_TEXT_CLASS[state.integrity]
  const statusHeadline = runner.queryError ? '状态待确认' : isTerminating
    ? `正在终止${runVerb(runKind)}`
    : isExecuting
      ? `正在${runVerb(runKind)}`
      : isQueued
        ? '等待执行'
        : latestOutcome?.text ?? `${gate.gate === 'paused' ? '' : `${INTEGRITY_ICON[state.integrity]} `}${state.text}`
  const latestExecId = !isBusy ? latestRecord?.execution_id ?? null : null
  const statusNavId = runningExecId ?? latestExecId
  const goStatusNav = statusNavId
    ? () => navigate(`/accounts/${accountId}/executions/${statusNavId}`)
    : undefined

  // 定时任务：把存储的 crontab 反解成设置向导同款人话（命中预设时如「每 15 分钟 · 补发 2 次」）；
  // 命不中则退为「自定义执行节奏」。未来时刻统一使用服务端 APScheduler 真源，不在此处近似推算。
  const cronExpr = account.data?.cron_expr ?? ''
  const cronHuman = cronExpr && scheduleKind ? describeCron(scheduleKind, cronExpr, channelSchedule?.night, account.data?.channel_options.gm) : null

  // Hero 配置带（杠杆 / 品种控制 / 算法）：取自本组件已在轮询的账户详情，零新增请求。
  // 配置事实而非盈亏或偏离：中性色、零动效；每项兼作对应编辑分区的入口。
  const acc = account.data ?? readAlgorithmAccountPreview(accountId)
  const catalog = useSyncExternalStore(algorithmCatalog.subscribe, algorithmCatalog.getSnapshot, algorithmCatalog.getSnapshot)
  useEffect(() => {
    if (!catalog.data && !catalog.error) void algorithmCatalog.load()
  }, [catalog.data, catalog.error])
  const showShortLeverage = channelDescriptor?.ui.show_short_leverage ?? true
  const positionValueLabel = positionValueLabelOf(channelDescriptor?.ui)
  // 真源到位即写缓存：编辑页首帧同步读出，FLIP 落点不断档。
  useEffect(() => {
    if (acc) {
      writeAccountConfigSummary(accountId, acc, { showShortLeverage })
      writeAlgorithmAccountPreview(accountId, acc)
    }
  }, [acc, accountId, showShortLeverage, catalog.data])
  const cachedConfig = acc ? null : readAccountConfigSummary(accountId)
  /** 配置带常挂：详情未加载且缓存未命中时值位骨架占位（null）。 */
  const configLoading = acc == null && account.loading && cachedConfig == null
  const portfolioName =
    portfolioId != null ? (portfolios?.find((p) => p.id === portfolioId)?.name ?? null) : null
  // 保存响应先更新摘要，下一次成功读回后恢复使用轮询数据。
  const configAccount = savedConfig && (account.updatedAt ?? 0) <= savedConfig.time
    ? savedConfig.account
    : account.data
  const displayConfig = configAccount ?? acc
  const leverageText = displayConfig
    ? describeLeverage(displayConfig.long_leverage, displayConfig.short_leverage, showShortLeverage)
    : (cachedConfig?.leverage ?? null)
  const symbolsText = displayConfig
    ? describeSymbolControl(displayConfig.forbidden_symbols, displayConfig.risk_symbols)
    : (cachedConfig?.symbols ?? null)
  useEffect(() => subscribeAccountSettingsSave(accountId, updated => {
    setSavedConfig({ account: updated, time: Date.now() })
    writeAccountConfigSummary(accountId, updated, { showShortLeverage })
    void refreshAccount()
  }), [accountId, showShortLeverage, refreshAccount])
  // 算法摘要不收短：SINGLE-MAKER 等直接给完整参数句，配置带里整项分组 + 截断兜底。
  const algorithmText = acc
    ? algorithmScheduleSummary(algorithmRefOf(acc.algorithm), acc.algorithm_schedule?.length ?? 0, Object.keys(acc.product_algorithms ?? {}).length)
    : (cachedConfig?.algorithm ?? null)
  const emptyAlgorithmText = acc
    ? describeAlgorithmRef(algorithmRefOf(acc.empty_positions_algorithm))
    : (cachedConfig?.emptyAlgorithm ?? null)
  const onToggleStarted = async () => {
    if (togglingRef.current) return
    togglingRef.current = true
    setToggling(true)
    setToggleError(null)
    runtime.invalidate()
    const generation = ++toggleGeneration.current
    const next = !isStarted
    setStartedOverride(next)
    try {
      const updated = await updateAccount(accountId, { is_started: next })
      if (generation !== toggleGeneration.current) return
      setStartedOverride(updated.is_started)
      runtime.acceptSaved(updated.runtime_sync)
      toast(updated.runtime_sync?.status === 'synchronized' ? next ? '已启动自动执行' : '已暂停自动执行' : shortErrorReason(runtimeSyncMessage(updated.runtime_sync)))
      account.refresh()
      nextRun.refresh()
      onDashboardRefresh?.()
    } catch (e) {
      if (generation !== toggleGeneration.current) return
      setStartedOverride(null)
      setToggleError(e instanceof Error ? e : new Error(String(e)))
      void runtime.refresh()
    } finally {
      if (generation === toggleGeneration.current) { togglingRef.current = false; setToggling(false) }
    }
  }
  const onDelete = async () => {
    try {
      await deleteAccount(accountId)
      toast('账户已删除')
      onDashboardRefresh?.()
      navigate('/')
    } catch (e) {
      toast(shortErrorReason(e))
    }
  }
  const onRefreshAssets = async () => {
    const request = assetRefreshRequest.current
    if (request.busy) return
    request.busy = true
    connectedAssets.clearError()
    // 启停只使自己的请求失效；资产请求仅随账户切换或卸载失效。
    const generation = ++request.generation
    setRefreshingAssets(true)
    setAssetRefreshError(null)
    try {
      const refreshed = await refreshAccountAssets(accountId)
      if (generation !== request.generation) return
      await Promise.all([refreshAssetSnapshots(), refreshComparison(), account.refresh()])
      if (generation !== request.generation) return
      await onDashboardRefresh?.()
      if (generation !== request.generation) return
      toast(refreshed.cash_flow_sync === 'failed' ? '资产已刷新，出入金流水同步失败，请在出入金区域重试' : '账户资产已刷新')
    } catch (e) {
      if (generation === request.generation) {
        setAssetRefreshError(e instanceof Error ? e : new Error(String(e)))
        void account.refresh()
      }
    } finally {
      if (generation === request.generation) { request.busy = false; setRefreshingAssets(false) }
    }
  }

  const remark = item.remark
  const connectedAssets = useConnectedAssets(accountId, item.trade_channel, () => {
    void refreshAssetSnapshots()
    void refreshComparison()
    void account.refresh()
  })
  const targetSnapshotControl = (
    <TargetSnapshotControl
      evidence={accountEvidence}
      contextKey={accountId}
      snapshot={weights.data}
      loading={weights.loading}
      recalculating={weights.recalculating}
      error={weights.recalculateError}
      readError={weights.error}
      disabled={connection.status !== 'ready' || isExecuting || portfolioId == null}
      disabledReason={connection.status !== 'ready' ? '连接账户后可重新计算' : isExecuting ? '账户正在执行，结束后可重新计算' : portfolioId == null ? '账户未绑定组合' : undefined}
      variant="compact"
      onRecalculate={() => weights.recalculate().then(() => Promise.all([refreshComparison(), account.refresh()]))}
    />
  )

  return (
    <AccountConnectionContext.Provider value={{ accountId, handled: !disconnected && !account.error && (connection?.status === 'unavailable') }}><section>
      <RuntimeSyncStatus runtime={runtime} disabled={toggling} accountId={accountId} />
      <ErrorNotice accountId={accountId} intent="mutation" evidence={accountEvidence} title="自动执行配置保存失败" error={toggleError} onRetry={onToggleStarted} contextKey={accountId} />
      <ErrorNotice accountId={accountId} intent="mutation" evidence={accountEvidence} title="执行请求失败" error={runner.triggerError} contextKey={accountId} />
      <ErrorNotice accountId={accountId} intent="uncertain" title="状态待确认：执行状态查询失败" error={runner.queryError} onRetry={runner.resumeQuery} contextKey={accountId}
        evidence={[...accountEvidence, { label: 'execution_id', value: runner.executionId ?? '' }, { label: '最后已知状态', value: runner.lastStatus?.status ?? '已受理' }]} />
      {/* Hero */}
      <Card className="p-3">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
          <AccountOverviewPortfolio portfolioId={portfolioId} portfolioName={portfolioName} accountId={accountId} />
          {gate.gate === 'paused' && <Chip>{gate.label}</Chip>}
          <AccountConnectionStatus accountId={accountId} independentMarketData={channelDescriptor?.independent_market_data} />
          <AccountActions
            archiveAction={(className) => <ArchiveAction kind="account" id={accountId} name={item.name} className={className}
              onChanged={async () => { await onDashboardRefresh?.(); await account.refresh() }} />}
            name={item.name}
            isStarted={isStarted}
            running={isBusy}
            hasPendingSupplement={!!account.data?.has_pending_supplement}
            executing={isExecuting}
            terminating={terminating}
            onExec={() => runner.start('exec')}
            onClear={() => runner.start('clear')}
            onTerminate={terminate}
            toggling={toggling}
            onToggleStarted={onToggleStarted}
            onEdit={() => openSettings('basic')}
            onCopy={() => setCopyOpen(true)}
            onDelete={onDelete}
          />
        </div>
        {(remark || account.data?.copied_from_account_name) && (
          <div className="mt-2 mb-2 flex min-w-0 items-center gap-2 leading-5">
            {remark && <OverflowText className="max-w-[520px] text-[14px] text-ink-2" text={remark} />}
            {remark && account.data?.copied_from_account_name && <span className="shrink-0 text-[12px] text-ink-3" aria-hidden>·</span>}
            {account.data?.copied_from_account_name && (
              <span className="inline-flex min-w-0 max-w-[40%] shrink-0 items-center gap-1 text-[12px] text-ink-3">
                <span className="shrink-0">复制自</span>
                {account.data.copied_from_account_id && useDomainStore.getState().accounts?.some((a) => a.account_id === account.data?.copied_from_account_id) ? (
                  <Link className="min-w-0 hover:text-ink-2 hover:underline" to={`/accounts/${account.data.copied_from_account_id}`}>
                    <OverflowText text={account.data.copied_from_account_name} />
                  </Link>
                ) : <OverflowText text={account.data.copied_from_account_name} />}
              </span>
            )}
          </div>
        )}

        <div className="mt-2 flex flex-wrap items-end gap-x-6 gap-y-2">
          <AccountOverviewEquity accountId={accountId} equity={equity} currency={item.currency}
            availableCash={estimate?.available ?? item.available_cash ?? null}
            observedAt={estimate?.observed_at ?? item.asset_observed_at}
            estimateBase={estimate?.base}
            estimateToggle={toggle}
            refreshing={refreshingAssets || connectedAssets.refreshing}
            refreshDisabledReason={connection.status !== 'ready' ? '连接账户后可刷新资产' : undefined}
            onRefresh={onRefreshAssets}
            feedback={<AssetRefreshFeedback accountId={accountId} manualError={assetRefreshError} automaticError={connectedAssets.error} />}
            summary={<span className="inline-flex items-baseline whitespace-nowrap text-[14.5px] text-ink-2">
              <TodayPnl pnl={pnl} tradingDay={tradingDay} />
              {item.performance?.status !== 'ready' && <PerformanceStatus status={item.performance?.status} />}
            </span>}
          />
          <div className="ml-auto flex min-w-0 justify-end">
            <PerformanceCurveLink accountId={accountId} summary={item.performance} source="detail" width={200} height={48} />
          </div>
        </div>

        <div className="mt-1.5 flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1">
          <div className="flex min-w-0 flex-wrap items-center gap-x-1 gap-y-1 text-[13px] text-ink-3">
            {latestRecord && latestOutcome ? (
              <div>
                {formatRecentExecution(latestRecord.created_at, Date.now())}
                {latestOutcome.symbolCount != null && latestOutcome.symbolCount > 0 ? ` · ${latestOutcome.symbolCount} 个品种` : ''}
                {latestOutcome.tradeCount == null ? ' · 成交信息未获取' : latestOutcome.tradeCount > 0 ? ` · ${latestOutcome.tradeCount} 笔成交` : ' · 未记录成交'}
              </div>
            ) : <ScheduleSummary lastExecutedAt={null} nextRunAt={nextRun.data?.next_execution_times[0] ?? null} />}
          </div>
          <div
            className={`relative inline-flex max-w-full min-w-0 items-center gap-2 text-[14px] font-semibold tracking-tight transition-[padding-left] duration-[440ms] ease-[cubic-bezier(.4,0,.2,1)] motion-reduce:transition-none ${
              isBusy ? 'pl-[18px]' : 'pl-0'
            } ${isTerminating ? 'text-warn' : isBusy ? 'text-accent' : idleStatusTextClass}${
              statusNavId ? ' cursor-pointer hover:opacity-80' : ''
            }`}
            role={statusNavId ? 'link' : undefined}
            tabIndex={statusNavId ? 0 : undefined}
            title={latestExecId ? latestOutcome?.text || '查看执行详情' : undefined}
            onClick={goStatusNav}
            onKeyDown={
              goStatusNav
                ? (e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault()
                      goStatusNav()
                    }
                  }
                : undefined
            }
          >
            {/* 圆点绝对定位、落进 padding-left 腾出的 18px 里：进执行时靠容器 padding 过渡把正文
                「温和推开」而非被撞开；圆点自身不占 flow、不推挤。my-auto 竖直居中（走 margin，
                不占 transform，避让 exec-breathe 的 scale）。 */}
            {isBusy && (
              <span className="exec-dot absolute left-0 top-0 bottom-0 my-auto h-2.5 w-2.5" aria-hidden />
            )}
            {/*
             * exec-flow 必须挂在真正有文字节点的层（textClassName），不能套在槽外：
             * background-clip:text + 透明字色只对「本元素自己的字」生效，套父级会让字消失。
             * 颜色也随 textClassName 按层快照（墨随句走）：旧句以旧色褪——琥珀告警句
             * 退场途中不会被瞬时染蓝；父级色只供箭头/相位副标等当前态元素。
             */}
            <InkRewrite
              text={statusHeadline}
              tone="prose"
              fluid
              className="min-w-0"
              textClassName={
                isTerminating
                  ? 'text-warn'
                  : isActivelyExecuting
                    ? 'text-accent exec-flow'
                    : isBusy
                      ? 'text-accent'
                      : idleStatusTextClass
              }
            />
            {/* 相位副标：外壳 phase-grow 让入场 footprint 宽度 0→内容（grid-fr，箭头随 reflow 挪、
                进执行那刻不被瞬时占位顶跳）；内层 phase-enter 管 opacity 淡入。相位词逐步推进走
                label 档日记换字（触发→冻结输入→算目标→下单→对账），宽变由内层 InkRewrite fluid 自理。
                首帧不播、纯 opacity 无 blur，不与主句流光抢；「·」静态钉住只重写相位词。 */}
            {isActivelyExecuting && (
              <span className="phase-grow">
                <span className="phase-enter inline-flex min-w-0 items-center gap-1 overflow-hidden whitespace-nowrap text-[16px] font-medium text-ink-2">
                  <span aria-hidden>·</span>
                  <InkRewrite text={phaseLabel(live?.phase)} tone="label" fluid />
                </span>
              </span>
            )}
            {isActivelyExecuting && live?.pendingExecutionId ? (
              <span className="text-[16px] font-medium text-ink-2">· 结束后再调一次</span>
            ) : null}
            {/* 可点暗示：执行中用生命体征箭头；失败「需要看看」用静止 →，色随父级琥珀。
                箭头纯 inline、只跟随 reflow（不再挂 transform-FLIP）：上游全走 CSS 布局过渡
                （槽宽 + 圆点 padding），箭头随之连续挪——单一范式，无采样、无自激。
                exec-arrow 自体漂移只在 running 时挂在此层。 */}
            {statusNavId && (
              <span
                className={`inline-block text-[16px] font-medium ${isActivelyExecuting ? 'exec-arrow' : ''}`}
                aria-hidden
              >
                →
              </span>
            )}
          </div>
        </div>

        <div
          role="status"
          aria-live="polite"
          aria-atomic="true"
          aria-hidden={!pausedWhileExecuting}
          inert={!pausedWhileExecuting}
          className={`grid transition-[grid-template-rows] duration-200 motion-reduce:transition-none ${pausedWhileExecuting ? 'grid-rows-[1fr]' : 'grid-rows-[0fr]'}`}
        >
          <div className="min-h-0 overflow-hidden">
            <p className="mt-1.5 text-[13px] leading-6 text-ink-2">{pauseExecutionNotice}</p>
          </div>
        </div>

        <div className="mt-2 flex flex-wrap items-center gap-x-6 gap-y-1.5 border-t border-line pt-2 text-[14px]">
          <AccountLeveragePopover accountId={accountId} account={configAccount} channel={channelDescriptor}
            value={configLoading ? null : (leverageText ?? '—')} />
          <AccountSymbolsPopover accountId={accountId} account={configAccount} loading={configLoading} text={symbolsText} />
          <div className="flex min-w-0 items-center gap-1.5">
            <AccountOverviewConfigButton
              label="算法"
              disabled={false} onClick={() => openAlgorithm('trade')}
              title="执行算法"
              value={configLoading ? null : (algorithmText ?? '—')}
            />
            {acc && <Tooltip content={acc.replay_recording_enabled ? '执行回放录制已开启，点击设置' : '执行回放录制已关闭，点击设置'}>
              <Link
                {...settingsLink(accountId, 'algorithm')}
                aria-label={acc.replay_recording_enabled ? '执行回放录制已开启，点击设置' : '执行回放录制已关闭，点击设置'}
                className="inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-sm text-ink-3 hover:text-ink-1 focus-visible:outline-2 focus-visible:outline-accent focus-visible:outline-offset-2"
              >
                {acc.replay_recording_enabled
                  ? <Video size={16} aria-hidden="true" />
                  : <VideoOff size={16} aria-hidden="true" />}
              </Link>
            </Tooltip>}
          </div>
          <AccountOverviewConfigButton
            label="清仓"
            disabled={false} onClick={() => openAlgorithm('empty')}
            title="清仓算法"
            value={configLoading ? null : (emptyAlgorithmText ?? '—')}
          />
          <AccountControlSummary accountId={accountId} />
          {acc && <div className="ml-auto flex items-center">
            <NotificationIndicator account={acc} executionId={latestRecord?.execution_id ?? null} />
          </div>}
        </div>
      </Card>
      <CopyAccountDialog accountId={accountId} name={item.name} isStarted={isStarted} isBusy={isBusy} open={copyOpen} onClose={() => setCopyOpen(false)} />

      <div className="mt-4 grid grid-cols-1 gap-4 md:grid-cols-3">
        <Card className="px-6 py-4 md:col-span-2">
          <HoldingsComparison
            observation={<>
              <AssetRefreshStatus result={currentOrders.assetRefresh} />
              {targetSnapshotControl}
            </>}
            actions={<>
              <CurrentOrdersButton state={currentOrders} />
              <Link
                {...settingsLink(accountId, 'holdings')}
                className="flex-none text-[13.5px] font-semibold text-accent hover:underline"
              >
                持仓明细 →
              </Link>
            </>}
            summary={showComparisonPanel && <>
              <div className={`text-[23px] font-[640] ${STATUS_TEXT_CLASS[driftLevel]}`}>
                {estimate?.projected ? '按账户回报估算' : planStale ? '持仓已更新，偏离待核对' : driftHeadline}
              </div>
              <div className="mt-1.5 text-[14px] text-ink-2">
                当前 {!estimate && !latestAssets ? '尚未查询' : holdingsCount == null ? '待刷新' : holdingsCount === 0 ? '空仓' : `${holdingsCount} 只`} · 目标 {targetCount > 0 || (weights.data?.calculated_at && !closedTargetCount) ? `${targetCount} 只` : '尚未计算'}
                {closedTargetCount > 0 && ` · ${closedTargetCount} 只休市跳过`}
              </div>
              {estimate && <div className="mt-1"><Exposure estimate={estimate} /></div>}
              {closedComparison && <p className="mt-1 text-[13px] text-ink-2">{closedComparison}</p>}
              {settled && <p className="mt-1 break-words text-[13px] text-ink-2">{settled} · 昨结算价估值</p>}
              {plan.off > 0 && (
                <>
                  <div className="mt-1 text-[14px] text-ink-2">
                    卖 {plan.sells} · 买 {plan.buys}{plan.flips > 0 ? ` · 翻向 ${plan.flips}` : ''}
                  </div>
                  {!quantityTarget && (
                    <>
                      <div className="mt-4 flex items-baseline justify-between gap-3 text-[13.5px]">
                        <span className="text-ink-2">预计换手</span>
                        <span className="num font-medium text-ink-1">{rebalanceTurnover(plan).toFixed(1)}%</span>
                      </div>
                      <DriftBar rows={plan.rows} />
                    </>
                  )}
                </>
              )}
            </>}
            table={comparisonLoading || showComparisonPanel ? {
              symbolControls: displayConfig,
              holdings: comparisonLoading ? null : currentHoldings,
              onSelect: (symbol, keyboardOpened) => setHoldingSelection({ accountId, symbol, keyboardOpened }),
              observed: positionsObserved,
              planStale,
              estimate,
              estimateEnabled,
              showWeight: estimateEnabled && quantityTarget,
              currency: item.currency,
              positionValueLabel,
              quantityMode: quantityTarget,
              strategyQuantity: quantityComparison?.strategy_quantity,
              quantityLabel: channelDescriptor?.units?.quantity_label,
            } : undefined}
          />
          <CurrentOrdersDialog state={currentOrders} units={channelDescriptor?.units} channel={item.trade_channel} estimate={estimate} estimateNotice={estimateNotice} />
          <HoldingDetailDialog estimateEnabled={estimateEnabled} estimate={estimate} symbol={selectedSymbol} restoreFocus={!!holdingSelection?.keyboardOpened}
            positions={positions} observed={positionsObserved} observedAt={observedAt}
            target={weights.data} orders={currentOrders} currency={item.currency} units={channelDescriptor?.units}
            refreshing={assetSnapshots.refreshing || weights.refreshing}
            dataStale={assetSnapshots.stale || !!assetSnapshots.error || weights.stale || !!weights.error}
            onClose={() => setHoldingSelection(null)}
            onRefresh={() => Promise.all([refreshAssetSnapshots(), reloadTargetSnapshot(), currentOrders.refresh()]).then(() => undefined)} />
          <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} title="资产快照读取失败" error={assetSnapshots.error} hasData={assetSnapshots.data != null} variant={assetSnapshots.data ? 'stale' : 'section'} updatedAt={assetSnapshots.updatedAt} onRetry={refreshAssetSnapshots} contextKey={accountId} />
          <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} title="目标快照读取失败" error={weights.error} hasData={weights.data != null} variant={weights.data ? 'stale' : 'section'} updatedAt={weights.updatedAt} onRetry={reloadTargetSnapshot} contextKey={accountId} />
          <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} contextKey={accountId}
            title="持仓与目标对照加载失败"
            error={comparisonError} hasData={comparison.data != null}
            variant={positions.length > 0 || weights.data != null ? 'stale' : 'section'}
            updatedAt={comparison.updatedAt}
            onRetry={() => Promise.all([refreshComparison(), weights.reloadSnapshot()]).then(() => undefined)}
          />
        </Card>

        <AutomaticExecutionCard
          accountId={accountId}
          rhythm={account.loading ? null : cronExpr
            ? `${cronHuman ?? '自定义执行节奏'} · ${account.data?.supplement ? `补发 ${account.data.supplement.count} 次` : '未设置补发'}`
            : '—'}
          lastExecutedAt={item.last_exec_at}
          nextRun={nextRun}
          rhythmNotice={<ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} contextKey={accountId}
            title="账户节奏加载失败"
            error={account.error} hasData={account.data != null}
            variant={account.stale ? 'stale' : 'compact'}
            updatedAt={account.updatedAt}
            onRetry={account.refresh}
          />}
          scheduleNotice={<ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} contextKey={accountId}
            title="自动执行计划加载失败"
            error={nextRun.error} hasData={nextRun.data != null}
            variant={nextRun.stale ? 'stale' : 'compact'}
            updatedAt={nextRun.updatedAt}
            onRetry={nextRun.refresh}
          />}
        />
      </div>

      {/* 近期活动 */}
      <div className="mx-0.5 mt-6 mb-3 flex flex-wrap items-center justify-between gap-x-3 gap-y-1.5">
        <span className="text-xs font-semibold tracking-wide text-ink-3">近期活动</span>
        <div className="ml-auto flex items-center gap-3 text-[13.5px] font-semibold text-accent">
          <Link to={`/accounts/${accountId}/executions`} className="hover:underline">全部执行记录 →</Link>
          <Link to={`/accounts/${accountId}/history`} className="hover:underline">实盘绩效 →</Link>
        </div>
      </div>
      <Card className="overflow-hidden">
        {activity.loading && <div className="px-6 py-4 text-[15px] text-ink-2">加载中…</div>}
        <div className="px-6">
          <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} contextKey={accountId}
            title="近期活动加载失败"
            error={activity.error} hasData={activity.data != null}
            variant={activity.stale ? 'stale' : 'section'}
            updatedAt={activity.updatedAt}
            onRetry={activity.refresh}
          />
        </div>
        {!activity.loading && !activity.error && (activity.data?.data.length ?? 0) === 0 && (
          <div className="px-6 py-4 text-[15px] text-ink-3">暂无执行或跳过记录。</div>
        )}
        {(() => {
          const { rows, truncated } = buildRecentActivity(activity.data?.data ?? [], {
            cap: 6,
            fetchLimit: RECENT_LIMIT,
          })
          const fmt = (t: string) => shanghaiLabel(t).slice(5, 16)
          return (
            <>
              {rows.length > 0 && (
                <div className="grid grid-cols-[max-content_max-content_minmax(0,1fr)] gap-x-3 sm:gap-x-5">
                  <div className="col-span-3 grid grid-cols-subgrid items-center px-3 py-2 text-xs font-medium text-ink-3 sm:px-6">
                    <span>时间</span>
                    <span className="grid items-center justify-items-end">
                      <span aria-hidden className="invisible col-start-1 row-start-1 font-normal">
                        <RecentAmount amount={10_000_000} currency={item.currency} />
                      </span>
                      <span className="col-start-1 row-start-1 inline-flex items-center gap-1 whitespace-nowrap">
                        <button type="button" aria-label="简写账户权益" aria-pressed={compactEquity}
                          title={compactEquity ? '显示完整账户权益' : '简写账户权益'}
                          className="inline-flex size-6 shrink-0 items-center justify-center rounded text-ink-2 hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent aria-pressed:text-accent"
                          onClick={() => setCompactEquity(value => !value)}>
                          <Hash size={15} aria-hidden />
                        </button>
                        账户权益
                      </span>
                    </span>
                    <span>执行结果</span>
                  </div>
                  {rows.map(row => {
                    const executionId = 'executionId' in row && row.executionId
                    const warning = row.type === 'partial' || row.type === 'fail' || row.type === 'terminated'
                      || (row.type === 'blocked' && row.sessionScope !== 'all')
                    const resultClass = warning ? 'text-warn'
                      : row.type === 'fill' ? 'font-medium text-ink-1'
                      : row.type === 'noop' ? 'text-ink-3' : 'text-ink-2'
                    const rowClass = 'col-span-3 grid grid-cols-subgrid items-center border-t border-line px-3 py-2.5 text-sm sm:px-6'
                    const cells = (
                      <>
                        <time dateTime={row.time} className="num whitespace-nowrap text-ink-3">{fmt(row.time)}</time>
                        <span className="text-right">
                          {'amount' in row && <RecentAmount amount={row.amount} currency={item.currency} compact={compactEquity} />}
                        </span>
                        <span className={`flex min-w-0 items-center justify-between gap-2 ${resultClass}`}>
                          <span className="min-w-0 wrap-anywhere">{recentRowText(row)}</span>
                          {executionId && <ChevronRight size={14} className="shrink-0 text-ink-3" aria-hidden />}
                        </span>
                      </>
                    )
                    return executionId ? (
                      <Link
                        key={row.key}
                        to={`/accounts/${accountId}/executions/${executionId}`}
                        className={`${rowClass} transition-colors hover:bg-bg-subtle focus-visible:bg-bg-subtle focus-visible:outline-offset-[-2px]`}
                      >
                        {cells}
                      </Link>
                    ) : <div key={row.key} className={rowClass}>{cells}</div>
                  })}
                </div>
              )}
              {truncated && (
                <Link
                  to={`/accounts/${accountId}/history`}
                  className="block border-t border-line px-6 py-3 text-center text-[14px] text-ink-3 hover:text-ink-2"
                >
                  更多历史见「实盘绩效」→
                </Link>
              )}
            </>
          )
        })()}
      </Card>
    </section></AccountConnectionContext.Provider>
  )
}

/**
 * 近期活动权益：数字与页头同一口径，单位走渠道声明的简短名（CNY→￥）。
 * 未带回权益时留空，由列布局保留对齐。
 */
function RecentAmount({ amount, currency, compact = false }: { amount: number | null; currency: string; compact?: boolean }) {
  if (amount == null) return null
  const unit = displayCurrencyUnit(currency)
  const label = compact && Math.abs(amount) >= 10_000
    ? `${amount < 0 ? '-' : ''}${fmtMoney(amount)}`
    : formatMoney(amount, 2)
  return (
    <span className="num whitespace-nowrap text-[14px] text-ink-2">
      {label}
      {unit ? <span className="ml-1 font-medium text-ink-3">{unit}</span> : null}
    </span>
  )
}

/** 仪表盘与账户路由共用的冷拉骨架。 */
export function AccountDetailSkeleton() {
  return (
    <SkeletonGroup label="正在加载账户详情">
      <Card className="p-3">
        <Skeleton className="h-5 w-40" />
        <Skeleton className="mt-[18px] h-8 w-52" />
        <Skeleton className="mt-2 h-4 w-44" />
        <div className="mt-6 border-t border-line pt-4">
          <Skeleton className="h-4 w-20" />
          <Skeleton className="mt-2 h-10 w-64" />
          <Skeleton className="mt-2 h-4 w-48" />
        </div>
        <div className="mt-4 flex gap-6 border-t border-line pt-3.5">
          <Skeleton className="h-3.5 w-28" />
          <Skeleton className="h-3.5 w-24" />
          <Skeleton className="h-3.5 w-40" />
          <Skeleton className="h-3.5 w-40" />
        </div>
      </Card>
      <div className="mt-4 grid grid-cols-1 gap-4 md:grid-cols-3">
        <Card className="min-h-[190px] px-6 py-4 md:col-span-2">
          <HoldingsComparison table={{ holdings: null, positionValueLabel: '货值' }} />
        </Card>
        <Card className="min-h-[190px] px-6 py-4">
          <Skeleton className="h-4 w-24" />
          <div className="mt-4 space-y-3 border-t border-line pt-3">
            <Skeleton className="h-4 w-full" />
            <Skeleton className="h-4 w-full" />
            <Skeleton className="h-4 w-4/5" />
          </div>
        </Card>
      </div>
      <div className="mt-6 mb-3"><Skeleton className="h-3 w-20" /></div>
      <Card className="px-6 py-4"><Skeleton className="h-4 w-full" /></Card>
    </SkeletonGroup>
  )
}
