import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { portfolioTargetState, type PortfolioTargetState } from '@/features/portfolio/portfolioCardSummary'
import { getPortfolioTargetSnapshot, getPortfolioTargetSnapshots, type PortfolioSnapshots } from '@/lib/api/portfolios'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'
import type { PortfolioLite, TargetWeightSnapshot } from '@/types/api'

export interface PortfolioTargetFetch {
  loading: boolean
  snapshot: TargetWeightSnapshot | null
  error: Error | null
  updatedAt: number | null
  state: PortfolioTargetState
  refresh: () => Promise<void>
}

type Source = [id: number, version: string]
type Entry = PortfolioTargetFetch & { version: string; request: AbortSignal }
const batchSize = 100

async function readGroup(ids: number[], signal: AbortSignal): Promise<PortfolioSnapshots> {
  if (ids.length !== 1) return getPortfolioTargetSnapshots(ids, signal)
  const id = ids[0]
  return { data: { [id]: await getPortfolioTargetSnapshot(id, signal) }, errors: {} }
}

/** 一批候选共享一次读取。独立重试只替换这一行，保留同版本的旧快照。 */
export function usePortfoliosTargets(portfolios: readonly PortfolioLite[] | null | undefined): Record<number, PortfolioTargetFetch> {
  const key = JSON.stringify((portfolios ?? []).flatMap(p => p.id == null ? [] : [[p.id, p.updated_at]]))
  const sources = useMemo<Source[]>(() => JSON.parse(key), [key])
  const [states, setStates] = useState<Record<number, Entry>>({})
  const controllers = useRef(new Set<AbortController>())

  const load = useCallback(async function request(group: Source[]): Promise<void> {
    const controller = new AbortController()
    const { signal } = controller
    controllers.current.add(controller)
    setStates(previous => {
      const next = { ...previous }
      for (const [id, version] of group) {
        const old = previous[id]?.version === version ? previous[id] : null
        const snapshot = old?.snapshot ?? null
        next[id] = {
          version, request: signal, snapshot, loading: true, error: null,
          state: old?.snapshot ? old.state : { kind: 'loading' },
          updatedAt: old?.updatedAt ?? null, refresh: () => request([[id, version]]),
        }
      }
      return next
    })
    let response: PortfolioSnapshots | undefined
    let failure: Error | null = null
    try {
      response = await readGroup(group.map(([id]) => id), signal)
    } catch (cause) {
      failure = cause instanceof Error ? cause : new Error(String(cause))
    } finally {
      controllers.current.delete(controller)
    }
    if (signal.aborted) return
    const now = Date.now()
    setStates(previous => {
      const next = { ...previous }
      for (const [id] of group) {
        const prior = previous[id]
        if (prior?.request !== signal) continue
        const fresh = response?.data[id]
        const error = fresh ? null : failure ?? new Error(response?.errors[id]?.error ?? '未收到组合目标快照')
        const snapshot = fresh ?? prior.snapshot
        next[id] = {
          ...prior, snapshot, error, loading: false, updatedAt: fresh ? now : prior.updatedAt,
          state: portfolioTargetState(snapshot, false, error, !!error),
        }
      }
      return next
    })
  }, [])

  const refresh = useCallback(() => {
    const batches = []
    for (let i = 0; i < sources.length; i += batchSize) batches.push(load(sources.slice(i, i + batchSize)))
    return Promise.all(batches)
  }, [sources, load])

  useEffect(() => {
    const active = controllers.current
    setStates(previous => Object.fromEntries(sources.filter(([id]) => previous[id]).map(([id]) => [id, previous[id]])))
    void refresh()
    return () => {
      for (const controller of active) controller.abort()
      active.clear()
    }
  }, [sources, refresh])
  useReadRecovery(refresh, sources.length > 0)

  // 版本更新的首帧也不能展示旧目标。
  return useMemo(() => Object.fromEntries(sources.flatMap(([id, version]) =>
    states[id]?.version === version ? [[id, states[id]]] : [],
  )), [sources, states])
}
