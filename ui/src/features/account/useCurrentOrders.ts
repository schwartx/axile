import { command, Fact } from '@/lib/api/runtime'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { cancelCurrentOrder, type AccountAssetRefresh, type CancelReceipt, type CurrentOrder } from '@/lib/api/orders'
import { currentOrderKey, mergeReceipts, reconcileLocalReceipts, updateLocalReceipt } from '@/features/account/currentOrdersModel'
import type { Ledger, Scope } from '@/features/account/useEquityEstimate'

export function useCurrentOrders(accountId: number, ledger: Ledger | null, setScope: (scope: Scope) => void) {
  const currentAccount = useRef(accountId)
  currentAccount.current = accountId
  const generation = useRef(0)
  const [assetResult, setAssetResult] = useState<{ accountId: number; result: AccountAssetRefresh | null } | null>(null)
  const finishAssetRefresh = useCallback((result: AccountAssetRefresh | null | undefined, token: number) => {
    if (currentAccount.current !== accountId || generation.current !== token) return
    setAssetResult({ accountId, result: result ?? null })
  }, [accountId])
  const beginAssetRefresh = useCallback(() => {
    const token = ++generation.current
    setAssetResult({ accountId, result: { status: 'pending', message: '正在核对持仓' } })
    return (result: AccountAssetRefresh | null | undefined) => finishAssetRefresh(result, token)
  }, [accountId, finishAssetRefresh])
  useEffect(() => () => { generation.current++ }, [accountId])
  const result = assetResult?.accountId === accountId ? assetResult.result : null
  const connectionReady = !!ledger?.ready
  const [openFor, setOpenFor] = useState<number | null>(null)
  const instance = ledger?.orders?.instanceId
  const session = useRef({ accountId, instance, pending: new Set<string>() })
  // 暂时没有快照时仍保留同会话的未决请求，确认换代后隔离所有迟到响应。
  if (session.current.accountId !== accountId || (instance && session.current.instance !== instance)) {
    session.current = { accountId, instance, pending: new Set<string>() }
  }
  const current = session.current
  const [local, setLocal] = useState<{ session: typeof current; values: CancelReceipt[] }>({ session: current, values: [] })
  const [checking, setChecking] = useState<typeof current | null>(null)
  const [failure, setFailure] = useState<{ session: typeof current; error: Error } | null>(null)
  const data = ledger?.orders ?? null
  const connected = !!data
  const refreshError = failure?.session === current ? failure.error : null
  const error = useMemo(() => data?.error ? new Error(data.error) : refreshError, [data?.error, refreshError])
  const refresh = useCallback(async () => {
    if (!connectionReady) return
    setChecking(current)
    setFailure(null)
    try {
      await command(accountId, 'sync', { facts: [Fact.OPEN_ORDERS] })
    }
    catch (error) {
      if (session.current !== current) return
      setFailure({ session: current, error: error instanceof Error ? error : new Error(String(error)) })
    }
    finally { setChecking(previous => previous === current ? null : previous) }
  }, [accountId, connectionReady, current])
  const open = openFor === accountId
  const query = { data, error, refreshError, stale: !connected || !connectionReady || !!error,
    loading: false, refreshing: checking === current,
    updatedAt: data && (data.complete || data.data.length > 0 || data.count != null) ? Date.parse(data.sampledAt) : null, refresh }
  const snapshot = query.data
  useEffect(() => {
    if (!snapshot?.cancellations.length) return
    setLocal(previous => {
      if (previous.session !== current || !previous.values.length) return previous
      const values = reconcileLocalReceipts(snapshot.cancellations, previous.values)
      return values.every((value, index) => value === previous.values[index]) ? previous : { session: current, values }
    })
  }, [current, snapshot])
  const receipts = mergeReceipts(snapshot?.cancellations ?? [], local.session === current ? local.values : [])
  const show = () => {
    setOpenFor(accountId)
  }
  const cancel = async (order: CurrentOrder) => {
    if (session.current !== current || query.stale || !snapshot?.complete || !snapshot.instanceId) return
    const key = currentOrderKey(order)
    if (current.pending.has(key)) return
    current.pending.add(key)
    const requestId = crypto.randomUUID()
    const receipt: CancelReceipt = { $typeName: 'axile.account.v1.CancelReceipt', requestId, orderId: order.orderId, symbol: order.symbol,
      state: 'submitting', message: '正在提交撤单请求', requestedAt: new Date().toISOString(), order }
    const save = (value: CancelReceipt) => {
      if (session.current !== current) return
      setLocal(previous => ({ session: current, values: updateLocalReceipt(previous.session === current ? previous.values : [], value) }))
    }
    save(receipt)
    try {
      save(await cancelCurrentOrder(accountId, order, requestId, snapshot.instanceId))
    } catch {
      // HTTP 失败也可能发生在柜台收到请求之后；保留未知状态，等待回报或人工核对。
      save({ ...receipt, state: 'unknown', message: '撤单结果待确认，请刷新核对；未自动重试' })
    } finally {
      current.pending.delete(key)
    }
  }
  return { accountId, connectionReady, query, open, show, close: () => setOpenFor(null), refresh, cancel, receipts,
    ledger, setScope, assetRefresh: result, beginAssetRefresh }
}

export type OrdersState = ReturnType<typeof useCurrentOrders>
