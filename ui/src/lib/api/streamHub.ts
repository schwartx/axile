import { fromBinary } from '@bufbuild/protobuf'
import { FleetFrameSchema } from './runtime/account_pb'
import { envelope, type Subscription } from './fleet'
import { apiSend } from '@/lib/api/client'
import type { FeedEvent } from '@/features/notification/browserNotifications'

export const topics = ['control', 'time_check'] as const
type Topic = typeof topics[number]
export type PageRequest =
  | Subscription
  | { type: 'notifications'; query: string }
  | { type: 'retry' | 'snapshot'; topic: Topic; stream: string }
  | { type: 'leave' }
export type HubEvent =
  | { type: 'frame'; name: string; data: unknown; stream: string }
  | { type: 'notification'; event: FeedEvent }
  | { type: 'disconnected' }
  | { type: 'watchLost' }
  | { type: 'watchReady' }
  | { type: 'fleet'; id: number; payload?: Uint8Array }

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

const pages = new Map<MessagePort, Map<number, number>>()
function broadcast(message: HubEvent) {
  for (const port of pages.keys()) port.postMessage(message)
}

let socket: WebSocket | undefined
let nextId = 0
const retry = new Backoff()
const routes = new Map<number, { port: MessagePort; request: Subscription }>()

function change(port: MessagePort, request: Subscription) {
  const ids = pages.get(port)!
  const key = ids.get(request.id)
  if (request.payload === undefined) {
    if (key === undefined) return
    ids.delete(request.id)
    routes.delete(key)
    if (socket?.readyState === WebSocket.OPEN) socket.send(envelope(request.accountId, key))
    return
  }
  const token = ++nextId
  ids.set(request.id, token)
  routes.set(token, { port, request })
  if (socket?.readyState === WebSocket.OPEN) socket.send(envelope(request.accountId, token, request.payload))
}

function openFleet() {
  if (!pages.size || socket) return
  const url = new URL('/api/v1/fleet', self.location.href)
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
  const ws = socket = new WebSocket(url)
  ws.binaryType = 'arraybuffer'
  let waiting = false
  const timer = setInterval(() => {
    if (waiting) return ws.close()
    if (ws.readyState === WebSocket.OPEN) { waiting = true; ws.send(new Uint8Array()) }
  }, 2500)
  ws.onopen = () => {
    retry.reset()
    broadcast({ type: 'watchReady' })
    for (const [token, { request }] of routes) ws.send(envelope(request.accountId, token, request.payload))
  }
  ws.onmessage = ({ data }) => {
    if (socket !== ws) return
    waiting = false
    if (!data.byteLength) return
    const frame = fromBinary(FleetFrameSchema, new Uint8Array(data))
    const route = routes.get(frame.subscriptionId)
    if (route && route.request.accountId === Number(frame.accountId)) {
      route.port.postMessage({ type: 'fleet', id: route.request.id, payload: frame.payload })
    }
  }
  ws.onclose = () => {
    clearInterval(timer)
    if (socket !== ws) return
    socket = undefined
    broadcast({ type: 'watchLost' })
    if (pages.size) retry.schedule(openFleet)
  }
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
  broadcast({ type: 'disconnected' })
}

function listenBusiness(source: EventSource) {
  source.addEventListener('stream.ready', e => { stream = JSON.parse(e.data) })
  for (const topic of topics) {
    const events = ['snapshot', 'update', 'error']
    for (const kind of events) {
      const name = topic + '.' + kind
      source.addEventListener(name, e => {
        if (kind === 'snapshot') awaiting.delete(topic)
        let data
        try { data = JSON.parse((e as MessageEvent<string>).data) }
        catch {
          broadcast({ type: 'frame', name: topic + '.error', data: { message: '实时事件格式无效' }, stream })
          requestSnapshot(topic)
          return
        }
        const frame: HubEvent = { type: 'frame', name, data, stream }
        snapshots.set(topic, kind === 'snapshot' ? frame : null)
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
  pages.set(port, new Map())
  if (socket?.readyState === WebSocket.OPEN) port.postMessage({ type: 'watchReady' })
  openFleet()
  if (!stopBusiness) stopBusiness = connect('/api/v1/events/stream', listenBusiness, disconnected)
  for (const [topic, snapshot] of snapshots) {
    if (snapshot) port.postMessage(snapshot)
    else requestSnapshot(topic, true)
  }
  const leave = () => {
    const ids = pages.get(port)
    if (!ids) return
    for (const [id, token] of ids) change(port, { type: 'fleet', id, accountId: routes.get(token)!.request.accountId })
    pages.delete(port)
    port.close()
    if (!pages.size) {
      retry.reset()
      socket?.close()
      socket = undefined
      stopBusiness?.()
      stopBusiness = undefined
      disconnected()
      syncNotifications('')
    }
  }
  port.addEventListener('close', leave)
  port.onmessage = ({ data }: MessageEvent<PageRequest>) => {
    if (data.type === 'leave') leave()
    else if (data.type === 'fleet') change(port, data)
    else if (data.type === 'notifications') syncNotifications(data.query)
    else if (data.stream === stream) {
      if (data.type === 'snapshot' && !awaiting.has(data.topic)) restored(data.topic)
      else if (data.type === 'retry') requestSnapshot(data.topic)
    }
  }
}
