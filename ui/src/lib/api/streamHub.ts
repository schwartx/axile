import { apiSend } from '@/lib/api/client'
import type { FeedEvent } from '@/features/notification/browserNotifications'

export const topics = ['execution', 'control', 'connection', 'orders', 'time_check'] as const
type Topic = typeof topics[number] | 'equity'
export type PageRequest =
  | { type: 'equity'; ids: number[] }
  | { type: 'notifications'; query: string }
  | { type: 'retry' | 'snapshot'; topic: Topic; stream: string }
  | { type: 'leave' }
export type HubEvent =
  | { type: 'frame'; name: string; data: unknown; stream: string }
  | { type: 'notification'; event: FeedEvent }
  | { type: 'disconnected' }

class Backoff {
  private timer?: number
  private delay = 1000

  schedule(run: () => void) {
    if (this.timer !== undefined) return
    this.timer = setTimeout(() => {
      this.timer = undefined
      run()
    }, Math.min(30000, this.delay * (0.9 + Math.random() * 0.2)))
    this.delay = Math.min(30000, this.delay * 2)
  }

  reset() {
    clearTimeout(this.timer)
    this.timer = undefined
    this.delay = 1000
  }
}

// CONNECTING 由浏览器自行恢复。只有 CLOSED 才需要重建 EventSource。
function connect(path: string, listen: (source: EventSource) => void, lost?: () => void) {
  const retry = new Backoff()
  let source: EventSource
  function open() {
    source = new EventSource(path)
    source.onopen = () => retry.reset()
    source.onerror = () => {
      lost?.()
      if (source.readyState === EventSource.CLOSED) retry.schedule(open)
    }
    listen(source)
  }
  open()
  return () => {
    retry.reset()
    source.close()
  }
}

const pages = new Map<MessagePort, number[]>()
function broadcast(message: HubEvent) {
  for (const port of pages.keys()) port.postMessage(message)
}

let equityId = ''
let revision = 0
let selection = ''
const equityRetry = new Backoff()
function syncEquity() {
  if (!equityId) return
  const ids = [...new Set([...pages.values()].flat())].sort((a, b) => a - b)
  if (selection === ids.join(',')) return
  selection = ids.join(',')
  equityRetry.reset()
  const id = equityId
  const version = ++revision
  const send = () => {
    void apiSend('PUT', `/events/stream/${id}/equity?version=${version}`, ids).catch(() => {
      if (id === equityId && version === revision) equityRetry.schedule(send)
    })
  }
  send()
}

function bindEquity(id: string) {
  equityRetry.reset()
  equityId = id
  selection = ''
  revision = 0
  syncEquity()
}

let stream = ''
// 只有最后一帧仍是全量时才能直接交给新页面。收到增量后按需重新取快照。
const snapshots = new Map<Topic, HubEvent | null>()
const pending = new Map<Topic, Backoff>()
const awaiting = new Set<Topic>()
function requestSnapshot(topic: Topic, immediate = false) {
  if (!stream || awaiting.has(topic)) return
  snapshots.delete(topic)
  awaiting.add(topic)
  const retry = pending.get(topic) ?? new Backoff()
  pending.set(topic, retry)
  const send = () => {
    void apiSend('POST', `/events/stream/${stream}/resubscribe/${topic}`).catch(() => {
      if (pending.get(topic) === retry) retry.schedule(send)
    })
  }
  if (immediate) send()
  else retry.schedule(send)
}

function restored(topic: Topic) {
  awaiting.delete(topic)
  pending.get(topic)?.reset()
  pending.delete(topic)
}

function disconnected() {
  stream = ''
  snapshots.clear()
  for (const topic of pending.keys()) restored(topic)
  bindEquity('')
  broadcast({ type: 'disconnected' })
}

function listenBusiness(source: EventSource) {
  source.addEventListener('stream.ready', e => { stream = JSON.parse(e.data) })
  for (const topic of [...topics, 'equity'] as const) {
    const events = topic === 'equity' ? ['ready', 'update', 'error'] : ['snapshot', topic === 'execution' ? 'event' : 'update', 'error']
    for (const kind of events) {
      const name = topic + '.' + kind
      source.addEventListener(name, e => {
        if (kind === 'snapshot' || kind === 'ready') awaiting.delete(topic)
        let data
        try { data = JSON.parse((e as MessageEvent<string>).data) }
        catch {
          broadcast({ type: 'frame', name: topic + '.error', data: { message: '实时事件格式无效' }, stream })
          requestSnapshot(topic)
          return
        }
        if (topic === 'equity') {
          if (kind === 'ready') {
            bindEquity(data)
            restored(topic)
            return
          }
          if (kind === 'error') bindEquity('')
          if (kind === 'update' && (!equityId || data?.version !== revision)) return
        }
        const frame: HubEvent = { type: 'frame', name, data, stream }
        if (topic !== 'equity') snapshots.set(topic, kind === 'snapshot' ? frame : null)
        broadcast(frame)
      })
    }
  }
}

let query = ''
const feeds = new Map<() => void, Set<string>>()
function syncNotifications(next: string) {
  if (query === next) return
  query = next
  const wanted = new Set([...new URLSearchParams(next)].map(([kind, id]) => kind + ':' + id))
  // 连续开启的栏目等新连接取得水位后再交接，关闭的栏目立即停止投递。
  for (const [stop, scopes] of feeds) {
    for (const scope of scopes) if (!wanted.has(scope)) scopes.delete(scope)
    if (!scopes.size) { stop(); feeds.delete(stop) }
  }
  if (!next) return
  const stop = connect('/api/v1/events/browser-notifications?' + next, source => {
    source.addEventListener('ready', () => {
      if (query !== next || !feeds.has(stop)) return
      for (const old of feeds.keys()) if (old !== stop) { old(); feeds.delete(old) }
    })
    source.onmessage = e => {
      const event: FeedEvent = JSON.parse(e.data)
      if (feeds.has(stop) && wanted.has(event.kind + ':' + event.id)) broadcast({ type: 'notification', event })
    }
  })
  feeds.set(stop, wanted)
}

let stopBusiness: (() => void) | undefined
export function attachPage(port: MessagePort) {
  pages.set(port, [])
  if (!stopBusiness) stopBusiness = connect('/api/v1/events/stream', listenBusiness, disconnected)
  for (const [topic, snapshot] of snapshots) {
    if (snapshot) port.postMessage(snapshot)
    else requestSnapshot(topic, true)
  }
  const leave = () => {
    if (!pages.delete(port)) return
    port.close()
    if (pages.size) syncEquity()
    else {
      stopBusiness?.()
      stopBusiness = undefined
      disconnected()
      syncNotifications('')
    }
  }
  port.addEventListener('close', leave)
  port.onmessage = ({ data }: MessageEvent<PageRequest>) => {
    if (data.type === 'leave') leave()
    else if (data.type === 'equity') { pages.set(port, data.ids); syncEquity() }
    else if (data.type === 'notifications') syncNotifications(data.query)
    else if (data.stream === stream) {
      if (data.type === 'snapshot' && !awaiting.has(data.topic)) restored(data.topic)
      else if (data.type === 'retry') requestSnapshot(data.topic)
    }
  }
}
