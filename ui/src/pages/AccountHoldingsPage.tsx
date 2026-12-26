import { AccountPreview } from '@/features/account/RebalancePreview'
import { EstimatedHoldings } from '@/features/account/EstimatedHoldings'
import { useEquityEstimate } from '@/features/account/useEquityEstimate'
import { useAccountConnection } from '@/stores/liveConnection'
import { useConnectedAssets } from '@/features/account/useConnectedAssets'
import { useServiceDisconnected } from '@/lib/errorPresentation'
import { useCallback } from 'react'
import { AccountConnectionStatus } from '@/features/account/AccountConnectionStatus'
import { AccountConnectionContext } from '@/lib/accountConnection'
import { Skeleton, SkeletonLines } from '@/components/ui/Skeleton'
import { ErrorNotice } from '@/components/ui/ErrorNotice'
import type { BrokerType } from '@/types/api'
import { formatObservedAt } from '@/lib/scheduleTime'
import { PositionRecordsTable, SavedSignalHoldings } from '@/features/account/PositionRecordsTable'
import { HoldingsView } from '@/features/account/HoldingsView'
import { closedComparisonText } from '@/features/account/holdingPreview'
import { accountAssetTerms } from '@/features/dashboard/display'
import { TargetSnapshotControl } from '@/features/portfolio/TargetSnapshotControl'
import { getAccount, getAccountAssetSnapshots } from '@/lib/api/accounts'
import { useRead } from '@/lib/hooks/useRead'
import { useHoldingComparison } from '@/lib/hooks/useTargetSnapshot'
import { currencyOf, observedTotalAsset, positionsOfAssets, savedSignalObservation } from '@/lib/derive'
import { useDomainStore } from '@/stores/domain'
import { useBrokerDescriptor } from '@/stores/brokers'
import { isExecutingStatus } from '@/features/dashboard/execProgress'
import { useRunning } from '@/stores/liveExec'

function useHoldingsSnapshot(accountId: number, revision?: number | null) {
  return useRead(
    useCallback((s: AbortSignal) => getAccountAssetSnapshots(accountId, { limit: 1 }, s), [accountId]),
    { queryKey: `account:${accountId}:asset-snapshots:1`, revision },
  )
}

function ArchivedHoldings({ accountId, brokerType }: { accountId: number; brokerType: BrokerType }) {
  const snapshots = useHoldingsSnapshot(accountId)
  const broker = useBrokerDescriptor(brokerType)
  const snapshot = snapshots.data?.data[0]
  const positions = snapshot?.assets.positions
  return <section className="min-w-0">
    <h3 className="text-[15px] font-semibold text-ink-1">保存的持仓</h3>
    {snapshot && <p className="mt-1 mb-3 text-[13px] text-ink-3">资产快照 · <time dateTime={snapshot.created_at}>{formatObservedAt(snapshot.created_at)}</time></p>}
    <ErrorNotice accountId={accountId} intent="read" title="资产快照读取失败" error={snapshots.error}
      hasData={snapshots.data != null} onRetry={snapshots.refresh} />
    {(snapshots.data || !snapshots.error) && <PositionRecordsTable positions={positionsOfAssets(snapshot?.assets)}
      broker_type={brokerType} units={broker?.units} currency={snapshot?.assets.currency} loading={snapshots.loading && !snapshots.data}
      emptyText={Array.isArray(positions) ? '快照记录为空仓' : snapshot ? '快照未记录持仓明细' : '暂无保存的资产快照'} />}
  </section>
}

export function AccountHoldingsSection({ accountId, archived, brokerType }: { accountId: number; archived: boolean; brokerType: BrokerType }) {
  return archived ? <ArchivedHoldings accountId={accountId} brokerType={brokerType} /> : <ActiveHoldings key={accountId} accountId={accountId} />
}

/** 持仓、目标及调仓对照始终读取同一账户的执行器口径。 */
function ActiveHoldings({ accountId }: { accountId: number }) {
  const connection = useAccountConnection(accountId)
  const disconnected = useServiceDisconnected()
  const accounts = useDomainStore((s) => s.accounts)
  const item = accounts?.find((a) => a.account_id === accountId) ?? null
  const accountEvidence = [{ label: '账户', value: `${item?.name ?? ''} (#${accountId})` }]
  const assetTerms = accountAssetTerms(item?.broker_type)
  const running = useRunning(accountId)

  const account = useRead(useCallback((s: AbortSignal) => getAccount(accountId, s), [accountId]), {
    queryKey: `account:${accountId}`,
    revision: item?.updated_at,
  })
  const brokerType = item?.broker_type ?? account.data?.broker_type
  const descriptor = useBrokerDescriptor(brokerType)
  const { estimate, toggle, estimateEnabled } = useEquityEstimate(accountId, descriptor, connection.status === 'ready')
  const latestAssets = item?.ledger?.assets
  const saved = latestAssets ? null : savedSignalObservation(item)
  const { weights, comparison } = useHoldingComparison(accountId, item, latestAssets)
  const target = weights.data?.weights ?? {}
  const equity = observedTotalAsset(latestAssets, item?.total_asset)
  const connectedAssets = useConnectedAssets(accountId, brokerType, account.refresh)
  const portfolioId = item?.portfolio_id ?? account.data?.portfolio_id ?? null
  const holdingsStale = latestAssets?.positionsKnown === false || !Array.isArray(latestAssets?.positions)
  const closedComparison = closedComparisonText(comparison)

  return (
    <AccountConnectionContext.Provider value={{ accountId, handled: !disconnected && !account.error && connection.status === 'unavailable' }}><section>
      <div className="flex flex-wrap items-center gap-3">
        <h3 className="text-[15px] font-semibold text-ink-1">持仓明细</h3>
        <AccountConnectionStatus accountId={accountId} />
        {toggle && <div className="flex items-center gap-1 text-xs text-ink-3">{toggle}</div>}
      </div>

      <AccountPreview key={`${accountId}:${portfolioId}:${connection.status}`} accountId={accountId}
        disabled={connection.status !== 'ready' || isExecutingStatus(running?.status) || portfolioId == null} />
      {estimateEnabled && <EstimatedHoldings estimate={estimate} currency={currencyOf(item?.currency)} />}
      <div className="mt-3 min-w-0">
        {estimateEnabled && <h4 className="mb-2 text-sm font-semibold">持仓与目标</h4>}
        <div className="mb-3 border-b border-line pb-3">
          <TargetSnapshotControl
            evidence={accountEvidence}
            contextKey={accountId}
            snapshot={weights.data}
            loading={weights.loading}
            recalculating={weights.recalculating}
            error={weights.recalculateError}
            disabled={connection.status !== 'ready' || isExecutingStatus(running?.status) || portfolioId == null}
            disabledReason={connection.status !== 'ready' ? '连接账户后可重新计算' : isExecutingStatus(running?.status) ? '账户正在执行，结束后可重新计算' : portfolioId == null ? '账户未绑定组合' : undefined}
            onRecalculate={() => void weights.recalculate().then(() => account.refresh())}
          />
        </div>
        {weights.loading ? (
          <div aria-label="正在加载持仓与目标" aria-busy="true">
            <div className="flex items-center justify-between border-b border-line pb-3">
              <Skeleton className="h-4 w-28" />
              <Skeleton className="h-4 w-20" />
            </div>
            <SkeletonLines rows={6} className="mt-3" />
          </div>
        ) : saved ? (
          <SavedSignalHoldings observation={saved} units={descriptor?.units} />
        ) : !weights.data?.calculated_at ? (
          <div className="text-[15px] text-ink-3">目标权重计算后，可在这里查看持仓对照。</div>
        ) : holdingsStale ? (
          <div className="text-[15px] leading-relaxed text-warn">
            当前持仓尚未核实。
            <span className="mt-1 block text-ink-3">
              为避免给出「买入建仓」等错误调仓建议，这里暂不展示逐只对照；在账户详情刷新账户资产后即可查看。
            </span>
          </div>
        ) : (
          <>{closedComparison && <p className="mb-3 text-[13px] text-ink-2">{closedComparison}</p>}<HoldingsView
            executablePlan={comparison}
            target={target}
            rawTargets={weights.data?.raw_targets}
            equity={equity}
            currency={currencyOf(item?.currency)}
            assetLabel={assetTerms.shortLabel}
            sizing={weights.data?.sizing ?? null}
            quantityLabel={descriptor?.units.quantity_label ?? ''}
          /></>
        )}
        <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} title="账户详情读取失败" error={account.error} hasData={account.data != null} onRetry={account.refresh} contextKey={accountId} />
        <ErrorNotice accountId={accountId} intent="read" evidence={accountEvidence} title="连接后的资产更新未完成" error={connectedAssets.error} contextKey={accountId} />
      </div>
    </section></AccountConnectionContext.Provider>
  )
}
