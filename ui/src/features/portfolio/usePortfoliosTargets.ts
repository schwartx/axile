import { useCallback, useEffect, useRef, useState } from 'react'
import { ApiError } from '@/lib/api/client'
import { getPortfolioTargetSnapshot, getPortfolioTargetSnapshots, type PortfolioSnapshotResult } from '@/lib/api/portfolios'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'
import type { TargetWeightSnapshot } from '@/types/api'
import { portfolioTargetState, type PortfolioTargetState } from '@/features/portfolio/portfolioCardSummary'

export interface PortfolioTargetFetch {
  loading: boolean
  snapshot: TargetWeightSnapshot | null
  error: Error | null
  updatedAt: number | null
  state: PortfolioTargetState
}

const BATCH_SIZE = 50

async function readTargets(ids: number[], signal: AbortSignal): Promise<Record<number, PortfolioSnapshotResult>> {
  if (ids.length === 1) {
    const id = ids[0]!
    return { [id]: { snapshot: await getPortfolioTargetSnapshot(id, signal) } }
  }
  return getPortfolioTargetSnapshots(ids, signal)
}

/** 单卡重试只替换该卡的请求标记，不能取消同批其他组合。 */
export function usePortfoliosTargets(portfolioIds: (number | null | undefined)[], revision?: string) {
  const key = portfolioIds.filter((id): id is number => id != null).join(',')
  const [states, setStates] = useState<Record<number, PortfolioTargetFetch>>({})
  const pending = useRef(new Map<number, AbortController>())
  // 选择列表会把组合修改时间作为版本，不能在新版本下沿用旧目标。
  const [previousRevision, setPreviousRevision] = useState(revision)
  if (previousRevision !== revision) {
    setPreviousRevision(revision)
    setStates({})
  }
  const load = useCallback(async (ids: number[]) => {
    const controller = new AbortController()
    const active = pending.current
    for (const id of ids) active.set(id, controller)
    setStates(previous => {
      // 首次显示由列表共用 loading 占位，避免装载时全量再渲染一次。
      const existing = ids.filter(id => previous[id])
      if (!existing.length) return previous
      const next = { ...previous }
      for (const id of existing) {
        const prior = previous[id]!
        next[id] = {
          ...prior, loading: true, error: null,
          state: portfolioTargetState(prior.snapshot, true, null, false),
        }
      }
      return next
    })
    const loadBatch = async (batch: number[]): Promise<void> => {
      let results: Record<number, PortfolioSnapshotResult> = {}
      let failure: Error | null = null
      try {
        results = await readTargets(batch, controller.signal)
      } catch (cause) {
        if (controller.signal.aborted) return
        // 旧服务没有批量路由。逐卡发布结果，单条 404 或其他故障仍由该卡展示。
        if (batch.length > 1 && cause instanceof ApiError && cause.status === 404) {
          await Promise.all(batch.filter(id => active.get(id) === controller).map(id => loadBatch([id])))
          return
        }
        failure = cause instanceof Error ? cause : new Error(String(cause))
      }
      const current = batch.filter(id => active.get(id) === controller)
      if (!current.length) return
      for (const id of current) active.delete(id)
      const now = Date.now()
      setStates(previous => {
        const next = { ...previous }
        for (const id of current) {
          const prior = previous[id]
          const result = results[id]
          const error = failure ?? (!result ? new Error('未返回组合目标') :
            'error' in result ? new Error(result.error.error) : null)
          const snapshot = result && 'snapshot' in result ? result.snapshot : prior?.snapshot ?? null
          next[id] = {
            loading: false, snapshot, error, updatedAt: error ? prior?.updatedAt ?? null : now,
            state: portfolioTargetState(snapshot, false, error, !!error),
          }
        }
        return next
      })
    }
    // 各批独立提交，慢请求不阻挡后面的卡片。
    const batches = []
    for (let offset = 0; offset < ids.length; offset += BATCH_SIZE) {
      batches.push(loadBatch(ids.slice(offset, offset + BATCH_SIZE)))
    }
    await Promise.all(batches)
  }, [])
  const reload = useCallback(() => {
    for (const controller of new Set(pending.current.values())) controller.abort()
    return load(key.split(',').filter(Boolean).map(Number))
  }, [key, load])
  useEffect(() => {
    const active = pending.current
    const ids = new Set(key.split(',').filter(Boolean))
    setStates(previous => Object.keys(previous).every(id => ids.has(id))
      ? previous
      : Object.fromEntries(Object.entries(previous).filter(([id]) => ids.has(id))))
    void reload()
    return () => {
      for (const controller of new Set(active.values())) controller.abort()
      active.clear()
    }
  }, [key, reload, revision])
  useReadRecovery(reload)
  const refresh = useCallback((id: number) => load([id]), [load])
  return { states, refresh }
}
