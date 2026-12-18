import { fleet, type AccountUpdate } from '@/lib/api/runtime'
import { apiSend } from '@/lib/api/client'
import type { FeedEvent } from '@/features/notification/browserNotifications'

export const topics = ['control', 'time_check'] as const
type Topic = typeof topics[number]
export type PageRequest =
  | { type: 'equity'; ids: number[] }
  | { type: 'orders'; ids: number[] }
  | { type: 'notifications'; query: string }
  | { type: 'retry' | 'snapshot'; topic: Topic; stream: string }
  | { type: 'leave' }
export type HubEvent =
  | { type: 'frame'; name: string; data: unknown; stream: string }
  | { type: 'notification'; event: FeedEvent }
  | { type: 'disconnected' }
  | { type: 'watchLost' }
  | { type: 'watch'; update: AccountUpdate }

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

const pages = new Map<MessagePort, { equity: number[]; orders: number[] }>()
function broadcast(message: HubEvent) {
  for (const port of pages.keys()) port.postMessage(message)
}

let ready: AccountUpdate | undefined
let controller: AbortController | undefined
const watchRetry = new Backoff()
let desired = { equityAccounts: [] as bigint[], orderAccounts: [] as bigint[] }
let applied = desired
let selecting = false
let timer: number | undefined

async function select() {
  if (selecting) return
  selecting = true
  try {
    while (ready?.subscription && desired !== applied) {
      const target = desired
      const current = ready
      try {
        await fleet.select({ ...target, subscription: current.subscription }, { signal: controller?.signal, timeoutMs: 5000 })
      } catch {
        if (ready === current) {
          controller?.abort()
          reconnect()
          return
        }
        continue
      }
      if (ready === current) applied = target
    }
  } finally { selecting = false }
}

function reconnect() {
  ready = undefined
  broadcast({ type: 'watchLost' })
  watchRetry.schedule(connectWatch)
}

async function connectWatch() {
  if (!pages.size) return
  controller = new AbortController()
  const { signal } = controller
  applied = desired
  try {
    for await (const update of fleet.watch(applied, { signal })) {
      if (signal.aborted) return
      if (!update.accountId && update.reset) {
        ready = { ...update }
        update.subscription = ''
        void select()
      } else {
        watchRetry.reset()
        if (!update.accountId) continue
      }
      broadcast({ type: 'watch', update })
    }
  } catch {
    // 断流期间各账户按采样时间独立过期。
  }
  if (!signal.aborted) reconnect()
}

function syncWatch() {
  clearTimeout(timer)
  if (!pages.size) {
    controller?.abort()
    controller = ready = undefined
    watchRetry.reset()
    return
  }
  timer = setTimeout(() => {
    const ids = (key: 'equity' | 'orders') => [...new Set([...pages.values()].flatMap(page => page[key]))].sort((a, b) => a - b).map(BigInt)
    const equityAccounts = ids('equity')
    const orderAccounts = ids('orders')
    if (controller && String(equityAccounts) === String(desired.equityAccounts) && String(orderAccounts) === String(desired.orderAccounts)) return
    desired = { equityAccounts, orderAccounts }
    if (!controller) void connectWatch()
    else void select()
  }, 75)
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
  pages.set(port, { equity: [], orders: [] })
  if (ready) port.postMessage({ type: 'watch', update: { ...ready, subscription: '' } })
  syncWatch()
  if (!stopBusiness) stopBusiness = connect('/api/v1/events/stream', listenBusiness, disconnected)
  for (const [topic, snapshot] of snapshots) {
    if (snapshot) port.postMessage(snapshot)
    else requestSnapshot(topic, true)
  }
  const leave = () => {
    if (!pages.delete(port)) return
    port.close()
    syncWatch()
    if (!pages.size) {
      stopBusiness?.()
      stopBusiness = undefined
      disconnected()
      syncNotifications('')
    }
  }
  port.addEventListener('close', leave)
  port.onmessage = ({ data }: MessageEvent<PageRequest>) => {
    if (data.type === 'leave') leave()
    else if (data.type === 'equity' || data.type === 'orders') {
      const page = pages.get(port)
      if (page) { page[data.type] = data.ids; syncWatch() }
    }
    else if (data.type === 'notifications') syncNotifications(data.query)
    else if (data.stream === stream) {
      if (data.type === 'snapshot' && !awaiting.has(data.topic)) restored(data.topic)
      else if (data.type === 'retry') requestSnapshot(data.topic)
    }
  }
}
