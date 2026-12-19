import { useAccountSummaries } from '@/lib/api/accountWatch'
import { useMemo } from 'react'
import { create } from 'zustand'
import { useDomainStore } from '@/stores/domain'
import type { AccountConnectionDetail } from '@/types/api'

interface State {
  frames: Record<number, AccountConnectionDetail>
  connected: boolean
}

export const useLiveConnection = create<State>(() => ({ frames: {}, connected: false }))

const inactive: AccountConnectionDetail = {
  status: 'uninitialized', worker_alive: false, observed_at: null, message: null, error: null,
}

const awaitingConnection: AccountConnectionDetail = {
  status: 'unknown', observed_at: null, message: '连接状态待同步', error: null,
}

/** 展示保留最近的 Watch 快照；不能用它判断操作是否可执行。 */
export function useAccountConnectionSnapshot(accountId: number): AccountConnectionDetail {
  useAccountSummaries([accountId])
  const frame = useLiveConnection(state => state.frames[accountId])
  const connected = useLiveConnection(state => state.connected)
  const saved = useDomainStore(state => state.accounts?.find(account => account.account_id === accountId)?.connection)
  return useMemo(() => {
    const current = frame ?? (connected ? inactive : awaitingConnection)
    if (!saved) return current
    if (!frame && connected) return { ...saved, error: null }
    return { ...current, last_success_at: saved.last_success_at, last_failure_at: saved.last_failure_at }
  }, [connected, frame, saved])
}

/** 事件流尚未同步或已断开时，不沿用旧的就绪结论或当前故障建议。 */
export function useAccountConnection(accountId: number): AccountConnectionDetail {
  const frame = useAccountConnectionSnapshot(accountId)
  const connected = useLiveConnection(state => state.connected)
  return useMemo(() => connected ? frame : {
    ...frame, status: 'unknown', worker_alive: undefined, sampled_at: null, observed_at: null,
    message: '连接状态待同步', error: null, presentation: null,
  }, [frame, connected])
}
