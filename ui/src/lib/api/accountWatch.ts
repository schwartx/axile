import { applyEquitySample, type Sample } from '@/features/account/equityStream'
import type { CurrentOrdersSnapshot } from '@/lib/api/orders'
import { decode, type AccountUpdate } from '@/lib/api/runtime'
import { useLiveConnection, type ConnectionEnvelope, type ConnectionFrame } from '@/stores/liveConnection'
import { useLiveExecStore } from '@/stores/liveExec'
import { useLiveOrders } from '@/stores/liveOrders'
import type { AccountConnectionDetail, MarketDataStatus } from '@/types/api'

const statuses: Record<string, AccountConnectionDetail['status']> = {
  ok: 'ready', error: 'unavailable', cooldown: 'unavailable', connecting: 'connecting',
  recovering: 'recovering', disconnected: 'disconnected', uninitialized: 'uninitialized',
}

function detail(base: AccountConnectionDetail, value: NonNullable<AccountUpdate['connection']>): AccountConnectionDetail {
  const trading = value.trading
  const session = trading?.session
  const status = value.manuallyDisconnected ? 'disconnected'
    : trading?.status === 'ok' && !value.ready ? 'recovering' : statuses[trading?.status ?? ''] ?? 'unknown'
  const failure = status === 'unavailable' && base.last_failure?.observed_at === session?.observedAt ? base.last_failure : null
  return {
    ...base, status, worker_alive: true, manually_disconnected: value.manuallyDisconnected,
    observed_at: session?.observedAt ?? null, sampled_at: new Date(Number(value.sampledAtMs)).toISOString(),
    message: value.manuallyDisconnected ? '账户连接已主动断开' : status === 'recovering' ? '账户尚未完成核对' : session?.message ?? null,
    label: status === 'unavailable' ? session?.label : null,
    error: failure?.error ?? null, presentation: failure?.presentation ?? null,
    progress: trading?.progressJson ? decode(trading.progressJson) : null,
    market_status: value.market && Number(value.market.sampledAtMs) + 5000 > Date.now() ? value.market.status as MarketDataStatus : null,
  }
}

export function createAccountWatch() {
  const active = new Map<string, ConnectionFrame>()
  const expiry = new Map<number, number>()
  const revisions = new Map<number, bigint>()
  let version = 0
  const stream_id = crypto.randomUUID()
  function orders(id: number, snapshot?: CurrentOrdersSnapshot) {
    useLiveOrders.getState().apply({ kind: 'update', stream_id, version: ++version,
      data: snapshot ? [{ account_id: id, snapshot }] : [], removed: snapshot ? [] : [id] })
  }
  function clear(id: number) {
    window.clearTimeout(expiry.get(id))
    expiry.delete(id)
    revisions.delete(id)
    applyEquitySample(id, null)
    orders(id)
    const run = useLiveExecStore.getState().running.get(id)
    if (run) useLiveExecStore.getState().applyEvent({ account_id: id, execution_id: run.executionId,
      kind: run.kind, phase: run.phase, status: run.status, progress_stale: true })
  }
  function directory(message: ConnectionEnvelope) {
    const store = useLiveConnection.getState()
    store.apply(message)
    if (store === useLiveConnection.getState()) return
    if (message.kind === 'snapshot') {
      useLiveOrders.getState().apply({ kind: 'snapshot', stream_id, version: ++version, data: [] })
      useLiveExecStore.setState({ connected: true, error: null })
    }
    const changed = new Set([...message.data.map(row => row.account_id), ...message.removed ?? []])
    for (const [key, row] of active) {
      if (message.kind === 'snapshot' || changed.has(row.account_id)) {
        active.delete(key)
        clear(row.account_id)
      }
    }
    for (const row of message.data) if (row.instance) active.set(row.instance, row)
  }
  function receive(update: AccountUpdate) {
    const row = active.get(update.instanceId)
    const value = update.connection
    if (!row || !value) return
    const id = row.account_id
    if (!update.reset && update.revision <= (revisions.get(id) ?? -1n)) return
    const ttl = Math.min(5000, Number(value.sampledAtMs) + 5000 - Date.now())
    if (ttl <= 0) return
    revisions.set(id, update.revision)
    window.clearTimeout(expiry.get(id))
    expiry.set(id, window.setTimeout(() => {
      clear(id)
      useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: { ...row.connection, status: 'unknown', message: '账户状态已过期' } } }))
    }, ttl))
    const connection = detail(row.connection, value)
    useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: connection } }))
    orders(id, value.ready && update.currentOrdersJson ? decode<CurrentOrdersSnapshot>(update.currentOrdersJson) : undefined)
    const equity = update.equity
    if (!value.ready || equity) applyEquitySample(id, value.ready && equity?.estimateJson && Number(equity.sampledAtMs) + 3000 > Date.now()
      ? decode<Sample>(equity.estimateJson) : null)
    const progress = update.execution
    const exec = useLiveExecStore.getState()
    const previous = exec.running.get(id)
    if (progress?.executionId) {
      exec.applyEvent({ account_id: id, execution_id: progress.executionId, kind: progress.kind, phase: progress.phase,
        status: progress.status.toLowerCase(), progress_stale: Number(progress.sampledAtMs) + 5000 <= Date.now() })
    } else if (progress && previous) {
      exec.applyEvent({ account_id: id, execution_id: previous.executionId, kind: previous.kind, phase: previous.phase, status: 'done' })
    }
  }
  function disconnect() {
    for (const row of active.values()) clear(row.account_id)
    active.clear()
    useLiveConnection.getState().disconnect()
    useLiveExecStore.getState().disconnect()
    useLiveOrders.getState().disconnect()
  }
  return { directory, receive, disconnect }
}
