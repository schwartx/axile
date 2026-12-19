import { useEffect, useRef } from 'react'
import { subscribeAccount } from './fleet'
import { WatchRequest_Topic as Topic, type AccountUpdate } from './runtime/account_pb'
import { decode } from './runtime'
import { useLiveConnection } from '@/stores/liveConnection'
import { useLiveExecStore } from '@/stores/liveExec'
import type { AccountConnectionDetail, MarketDataStatus } from '@/types/api'

const statuses: Record<string, AccountConnectionDetail['status']> = {
  ok: 'ready', error: 'unavailable', cooldown: 'unavailable', connecting: 'connecting',
  recovering: 'recovering', disconnected: 'disconnected', uninitialized: 'uninitialized',
}

function detail(value: NonNullable<AccountUpdate['connection']>): AccountConnectionDetail {
  const trading = value.trading
  const session = trading?.session
  const status = trading?.status === 'ok' && !value.ready ? 'recovering' : statuses[trading?.status ?? ''] ?? 'unknown'
  const presentation = status === 'unavailable' && session?.presentationJson
    ? decode<AccountConnectionDetail['presentation']>(session.presentationJson) : null
  return {
    status, worker_alive: true,
    observed_at: session?.observedAt ?? null, sampled_at: new Date(Number(value.sampledAtMs)).toISOString(),
    message: status === 'recovering' ? '账户尚未完成核对' : session?.message ?? null,
    label: status === 'unavailable' ? session?.label : null,
    error: null, presentation,
    progress: trading?.progressJson ? decode(trading.progressJson) : null,
    market_status: value.market && Number(value.market.sampledAtMs) + 5000 > Date.now() ? value.market.status as MarketDataStatus : null,
  }
}

function receive(id: number, update: AccountUpdate | null) {
  const exec = useLiveExecStore.getState()
  const previous = exec.running.get(id)
  if (!update?.connection) {
    useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: {
      status: 'unknown', observed_at: null, message: '账户订阅不可用', error: null,
    } } }))
    if (previous) exec.applyEvent({ account_id: id, execution_id: previous.executionId, kind: previous.kind,
      phase: previous.phase, status: previous.status, progress_stale: true })
    return
  }
  const connection = detail(update.connection)
  useLiveConnection.setState(s => ({ frames: { ...s.frames, [id]: connection } }))
  const progress = update.execution
  if (progress?.executionId) {
    exec.applyEvent({ account_id: id, execution_id: progress.executionId, kind: progress.kind, phase: progress.phase,
      status: progress.status.toLowerCase(), progress_stale: false })
  } else if (progress && previous) {
    exec.applyEvent({ account_id: id, execution_id: previous.executionId, kind: previous.kind, phase: previous.phase, status: 'done' })
  }
}

const readers = new Map<number, { count: number; stop: () => void }>()

function acquire(id: number) {
  const entry = readers.get(id) ?? { count: 0, stop: subscribeAccount(id, { topic: Topic.SUMMARY }, update => receive(id, update)) }
  entry.count++
  readers.set(id, entry)
  return () => {
    if (--entry.count) return
    readers.delete(id)
    entry.stop()
    useLiveConnection.setState(s => {
      const frames = { ...s.frames }
      delete frames[id]
      return { frames }
    })
  }
}

export function useAccountSummaries(ids: number[]) {
  const active = useRef(new Map<number, () => void>())
  useEffect(() => {
    const wanted = new Set(ids.filter(id => id > 0))
    for (const [id, stop] of active.current) {
      if (!wanted.has(id)) { stop(); active.current.delete(id) }
    }
    for (const id of wanted) if (!active.current.has(id)) active.current.set(id, acquire(id))
  }, [ids])
  useEffect(() => {
    const subscriptions = active.current
    return () => { subscriptions.forEach(stop => stop()); subscriptions.clear() }
  }, [])
}
