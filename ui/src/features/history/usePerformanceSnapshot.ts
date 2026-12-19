import { useCallback, useEffect, useSyncExternalStore } from 'react'
import { checkPerformance, performanceEntry, requestPerformanceRefresh } from '@/features/history/performanceCache'
import type { PerformanceRange } from '@/lib/api/performance'
import { useReadRecovery } from '@/lib/hooks/useReadRecovery'

export function usePerformanceSnapshot(id: number, range: PerformanceRange) {
  useReadRecovery(() => checkPerformance(id, range))
  const entry = performanceEntry(id, range)
  const subscribe = useCallback((listener: () => void) => { entry.listeners.add(listener); return () => { entry.listeners.delete(listener) } }, [entry])
  const state = useSyncExternalStore(subscribe, () => entry.state)
  useEffect(() => {
    let disposed = false
    void checkPerformance(id, range).then(() => {
      if (!disposed && entry.state.metadata?.status === 'empty' && !entry.state.statusError && !entry.state.refreshError) {
        void requestPerformanceRefresh(id)
      }
    })
    return () => { disposed = true }
  }, [id, range, entry])
  return { ...state, refresh: useCallback(() => requestPerformanceRefresh(id), [id]), check: useCallback(() => checkPerformance(id, range), [id, range]) }
}

export const useAnalysisSnapshot = usePerformanceSnapshot
