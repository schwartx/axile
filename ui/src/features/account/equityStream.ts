import type { Position } from '@/types/api'

export interface EstimatedPosition extends Position {
  symbol: string
  direction: '多头' | '空头'
  volume: number
  market_value: number
  price: number
  quote_time: string
  pnl: number
}

export interface Estimate {
  status: 'ok'
  base: number
  equity: number
  available: number
  observed_at: string
  positions: EstimatedPosition[]
}

export type Sample = Estimate | { status: 'refresh' | 'quotes' | 'busy' } | null
type Listener = (value: Sample) => void
const listeners = new Map<number, Set<Listener>>()
let stream: EventSource | null = null

// 一次渲染挂载的多张账户卡共用一条 SSE，避免占满浏览器同源连接。
function sync() {
  const query = new URLSearchParams()
  for (const id of listeners.keys()) query.append('account_id', String(id))
  const url = new URL('/api/v1/events/equity-estimates?' + query, location.origin).href
  const active = !document.hidden && listeners.size > 0
  if (active && stream?.url === url) return
  stream?.close()
  stream = null
  const clear = () => listeners.forEach(group => group.forEach(receive => receive(null)))
  if (!active) return clear()
  const source = new EventSource(url)
  stream = source
  source.onerror = () => { if (stream === source) clear() }
  source.onmessage = event => {
    if (stream !== source) return
    const data: Record<number, Sample> = JSON.parse(event.data)
    for (const [id, group] of listeners) {
      const sample = data[id]
      if (sample && sample.status !== 'busy') group.forEach(receive => receive(sample))
    }
  }
}

export function subscribeEstimate(accountId: number, receive: Listener) {
  const group = listeners.get(accountId) ?? new Set<Listener>()
  group.add(receive)
  listeners.set(accountId, group)
  document.addEventListener('visibilitychange', sync)
  queueMicrotask(sync)
  return () => {
    group.delete(receive)
    if (!group.size) listeners.delete(accountId)
    if (!listeners.size) document.removeEventListener('visibilitychange', sync)
    queueMicrotask(sync)
  }
}
