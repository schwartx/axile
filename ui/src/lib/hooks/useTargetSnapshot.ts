import { useCallback, useEffect, useRef, useState } from 'react'
import { useRead } from '@/lib/hooks/useRead'
import { refreshAccountTargetSnapshot } from '@/lib/api/accounts'
import type { AccountAssets } from '@/lib/api/runtime/account_pb'
import type { AccountOverview, TargetWeightSnapshot } from '@/types/api'

export function targetSnapshotIdentity(snapshot: TargetWeightSnapshot | null): string | null {
  if (!snapshot?.calculated_at) return null
  return [snapshot.calculated_at, snapshot.source, snapshot.execution_id, snapshot.context_account_id].join('|')
}

/** 把只读快照加载与会执行用户代码的主动重算分成两个明确动作。 */
export function useTargetSnapshot(
  reader: (signal: AbortSignal) => Promise<TargetWeightSnapshot>,
  recalculator: () => Promise<TargetWeightSnapshot>,
  queryKey: string,
) {
  const snapshot = useRead(reader, { queryKey })
  const refresh = useRecalculation(snapshot.data, queryKey, recalculator, snapshot.refresh)
  return { ...snapshot, reloadSnapshot: snapshot.refresh, ...refresh }
}

function useRecalculation(data: TargetWeightSnapshot | null, queryKey: string,
  recalculator: () => Promise<TargetWeightSnapshot>, reloadSnapshot?: () => Promise<unknown>) {
  const [recalculating, setRecalculating] = useState(false)
  const [recalculateError, setRecalculateError] = useState<Error | null>(null)
  const currentKey = useRef(queryKey)
  currentKey.current = queryKey
  const operation = useRef({ generation: 0, busy: false })
  useEffect(() => {
    const active = operation.current
    active.generation += 1
    active.busy = false
    setRecalculating(false)
    setRecalculateError(null)
    return () => { active.generation += 1 }
  }, [queryKey])
  const snapshotIdentityRef = useRef(targetSnapshotIdentity(data))

  useEffect(() => {
    const identity = targetSnapshotIdentity(data)
    if (identity !== snapshotIdentityRef.current) {
      snapshotIdentityRef.current = identity
      setRecalculateError(null)
    }
  }, [data])

  const recalculate = useCallback(async () => {
    const active = operation.current
    if (active.busy) return
    active.busy = true
    const generation = ++active.generation
    const valid = () => generation === active.generation && currentKey.current === queryKey
    setRecalculating(true)
    setRecalculateError(null)
    try {
      await recalculator()
      if (!valid()) return
      await reloadSnapshot?.()
      if (valid()) setRecalculateError(null)
    } catch (error) {
      if (valid()) setRecalculateError(error instanceof Error ? error : new Error(String(error)))
    } finally {
      if (valid()) { active.busy = false; setRecalculating(false) }
    }
  }, [queryKey, recalculator, reloadSnapshot])

  return {
    recalculating,
    recalculateError,
    recalculate,
  }
}

export function useHoldingComparison(id: number, item: AccountOverview | null, assets?: AccountAssets) {
  const data = item?.target ?? null
  // 与 accountWatch 的对照来源一致：模拟账本不依赖在途委托连接，实盘仍要求同代资产。
  const simulated = item?.broker_type === 'rebalance_signal'
  const observation = simulated && item.asset_observed_at ? {
    positions: item.positions, totalAsset: item.total_asset, observedAt: item.asset_observed_at,
    availableCash: item.available_cash ?? null,
  } : assets ? {
    positions: assets.positionsKnown ? assets.positions : null, totalAsset: assets.totalAsset, observedAt: assets.updateTime,
    availableCash: assets.unconvertedCash ? null : assets.availableCash,
  } : null
  const comparison = observation?.positions ? item?.comparison ?? null : null
  const refresh = useRecalculation(data, `account:${id}:${item?.portfolio_id}`, () => refreshAccountTargetSnapshot(id))
  return { weights: { data, loading: !item, ...refresh }, comparison, observation, simulated }
}
