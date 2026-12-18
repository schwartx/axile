import { commands, Fact } from '@/lib/api/runtime'
import type { SyncResult } from '@/lib/api/runtime/account_pb'
import { useCallback, useEffect, useRef, useState } from 'react'
import type { TradeChannel } from '@/types/api'
import { useAccountConnection } from '@/stores/liveConnection'

const requests = new Map<number, Promise<SyncResult>>()

/** 页面会话就绪后，自动刷新 CTP 以外的账户资产。 */
export function useConnectedAssets(accountId: number, tradeChannel: TradeChannel | undefined, onSaved: () => void) {
  const connection = useAccountConnection(accountId)
  const ready = connection.status === 'ready' && tradeChannel !== undefined && tradeChannel !== 'ctp'
  const saved = useRef(onSaved)
  saved.current = onSaved
  const [state, setState] = useState<{ accountId: number; refreshing: boolean; error: unknown }>({ accountId, refreshing: false, error: null })
  useEffect(() => {
    if (!ready) return
    let active = true
    setState({ accountId, refreshing: true, error: null })
    let request = requests.get(accountId)
    if (!request) {
      request = commands(accountId).sync({ facts: [Fact.ASSETS] }).finally(() => { requests.delete(accountId) })
      requests.set(accountId, request)
    }
    void request.then(result => {
      if (active) {
        saved.current()
        if (result.cashFlowSync === 'failed') setState({ accountId, refreshing: false, error: new Error('资产已刷新，出入金流水同步失败，请在出入金区域重试同步') })
      }
    }).catch(error => {
      if (active) setState({ accountId, refreshing: false, error })
    }).finally(() => {
      if (active) setState(previous => ({ ...previous, refreshing: false }))
    })
    return () => { active = false }
  }, [accountId, ready])
  const clearError = useCallback(() => setState(previous => previous.accountId === accountId ? { ...previous, error: null } : previous), [accountId])
  return { ...(state.accountId === accountId && ready ? state : { accountId, refreshing: false, error: null }), clearError }
}
