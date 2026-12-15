import { apiSend } from '@/lib/api/client'
import type { Position } from '@/types/api'

export interface EstimatedPosition extends Position {
  symbol: string
  direction: '多头' | '空头'
  volume: number
  market_value: number
  price: number
  quote_time: string
  pnl: number
  daily_holding_pnl: number | null
}

export interface Estimate {
  status: 'ok'
  base: number
  equity: number
  available: number
  observed_at: string
  positions: EstimatedPosition[]
}

export type Sample = Estimate | { status: 'refresh' | 'quotes' } | null
type Listener = (value: Sample) => void
const listeners = new Map<number, Set<Listener>>()
let streamId: string | null = null
let version = 0
let selected: string | null = ''
let retry: number | undefined

// 挂载多张卡片只提交一次选择。切换估值不关闭业务流，也不重建执行状态。
function sync() {
  if (!streamId) return
  const ids = [...listeners.keys()]
  const key = ids.join(',')
  if (key === selected) return
  selected = key
  window.clearTimeout(retry)
  const id = streamId
  const revision = ++version
  void apiSend('PUT', `/events/stream/${id}/equity?version=${revision}`, ids).catch(() => {
    if (id !== streamId || revision !== version) return
    selected = null
    retry = window.setTimeout(sync, 1000)
  })
}

export function bindEquityStream(id: string | null) {
  window.clearTimeout(retry)
  streamId = id
  version = 0
  selected = ''
  for (const group of listeners.values()) group.forEach(receive => receive(null))
  queueMicrotask(sync)
}

export function applyEquityFrame(frame: { version: number; data: Record<number, Sample> }) {
  if (!streamId || version !== frame.version) return
  for (const [id, group] of listeners) {
    group.forEach(receive => receive(frame.data[id] ?? null))
  }
}

export function subscribeEstimate(accountId: number, receive: Listener) {
  const group = listeners.get(accountId) ?? new Set<Listener>()
  group.add(receive)
  listeners.set(accountId, group)
  queueMicrotask(sync)
  return () => {
    group.delete(receive)
    if (!group.size) listeners.delete(accountId)
    queueMicrotask(sync)
  }
}
