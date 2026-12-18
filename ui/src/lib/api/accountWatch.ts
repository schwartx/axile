import { applyEquitySample, type Sample } from '@/features/account/equityStream'
import type { CurrentOrdersSnapshot } from '@/lib/api/orders'
import { decode, type AccountUpdate } from '@/lib/api/runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import { useLiveExecStore } from '@/stores/liveExec'
import { useLiveOrders } from '@/stores/liveOrders'
import type { AccountConnectionDetail, MarketDataStatus } from '@/types/api'

const statuses: Record<string, AccountConnectionDetail['status']> = {
  ok: 'ready', error: 'unavailable', cooldown: 'unavailable', connecting: 'connecting',
  recovering: 'recovering', disconnected: 'disconnected', uninitialized: 'uninitialized',
}

function detail(value: NonNullable<AccountUpdate['connection']>): AccountConnectionDetail {
  const trading = value.trading
  const session = trading?.session
  const status = value.manuallyDisconnected ? 'disconnected'
    : trading?.status === 'ok' && !value.ready ? 'recovering' : statuses[trading?.status ?? ''] ?? 'unknown'
  const presentation = status === 'unavailable' && session?.presentationJson
    ? decode<AccountConnectionDetail['presentation']>(session.presentationJson) : null
  return {
    status, worker_alive: true, manually_disconnected: value.manuallyDisconnected,
    observed_at: session?.observedAt ?? null, sampled_at: new Date(Number(value.sampledAtMs)).toISOString(),
    message: value.manuallyDisconnected ? '账户连接已主动断开' : status === 'recovering' ? '账户尚未完成核对' : session?.message ?? null,
    label: status === 'unavailable' ? session?.label : null,
    error: null, presentation,
    progress: trading?.progressJson ? decode(trading.progressJson) : null,
    market_status: value.market && Number(value.market.sampledAtMs) + 5000 > Date.now() ? value.market.status as MarketDataStatus : null,
  }
}

export function createAccountWatch() {
  const active = new Map<number, string>()
  const expiry = new Map<number, number>()
  const revisions = new Map<number, bigint>()
  let version = 0
  const stream_id = String(performance.now())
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
  function receive(update: AccountUpdate) {
    const id = Number(update.accountId)
    if (!id && update.reset) {
      if (useLiveConnection.getState().connected) return
      useLiveConnection.setState({ connected: true, frames: {} })
      useLiveOrders.getState().apply({ kind: 'snapshot', stream_id, version: ++version, data: [] })
      useLiveExecStore.setState({ connected: true, error: null })
      return
    }
    if (update.watchUnavailable) {
      clear(id)
      active.set(id, update.instanceId)
      useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: {
        status: 'unknown', observed_at: null, message: '账户订阅不可用', error: null,
      } } }))
      return
    }
    const value = update.connection
    if (!value) {
      if (active.get(id) !== update.instanceId) return
      clear(id)
      active.delete(id)
      useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: {
        status: 'disconnected', worker_alive: false, observed_at: null, message: '账户进程已退出', error: null,
      } } }))
      return
    }
    if (active.get(id) !== update.instanceId) {
      if (active.has(id)) clear(id)
      active.set(id, update.instanceId)
    }
    if (!update.reset && update.revision <= (revisions.get(id) ?? -1n)) return
    const ttl = Math.min(5000, Number(value.sampledAtMs) + 5000 - Date.now())
    if (ttl <= 0) return
    revisions.set(id, update.revision)
    window.clearTimeout(expiry.get(id))
    expiry.set(id, window.setTimeout(() => {
      clear(id)
      useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: { status: 'unknown', message: '账户状态已过期', observed_at: null, error: null } } }))
    }, ttl))
    const connection = detail(value)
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
    for (const id of active.keys()) clear(id)
    active.clear()
    useLiveConnection.setState({ connected: false })
    useLiveExecStore.getState().disconnect()
    useLiveOrders.getState().disconnect()
  }
  return { receive, disconnect }
}
