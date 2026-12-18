import { fleet, type AccountSummary, type EquitySample } from '@/lib/api/runtime'
import { apiSend } from '@/lib/api/client'
import type { FeedEvent } from '@/features/notification/browserNotifications'

export const topics = ['control', 'time_check'] as const
type Topic = typeof topics[number]
export type PageRequest =
  | { type: 'equity'; ids: number[] }
  | { type: 'notifications'; query: string }
  | { type: 'retry' | 'snapshot'; topic: Topic; stream: string }
  | { type: 'leave' }
export type HubEvent =
  | { type: 'frame'; name: string; data: unknown; stream: string }
  | { type: 'notification'; event: FeedEvent }
  | { type: 'disconnected' }
  | { type: 'watchLost' }
  | { type: 'watch'; update: AccountSummary }
  | { type: 'equity'; update: EquitySample }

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

let ready: AccountSummary | undefined
let stopWatch: (() => void) | undefined
let stopEquity: (() => void) | undefined
let equityKey = ''
let timer: number | undefined

function subscribe<T>(open: (signal: AbortSignal) => AsyncIterable<T>, receive: (update: T) => void, lost?: () => void) {
  const controller = new AbortController()
  const { signal } = controller
  const retry = new Backoff()
  async function run() {
    try {
      for await (const update of open(signal)) {
        if (signal.aborted) return
        receive(update)
        retry.reset()
      }
    } catch {
      // 各分区按原始采样时间独立过期。
    }
    if (!signal.aborted) {
      lost?.()
      retry.schedule(run)
    }
  }
  void run()
  return () => { controller.abort(); retry.reset() }
}

function syncEquity() {
  clearTimeout(timer)
  timer = setTimeout(() => {
    const ids = [...new Set([...pages.values()].flat())].sort((a, b) => a - b)
    if (ids.join(',') === equityKey) return
    equityKey = ids.join(',')
    stopEquity?.()
    stopEquity = ids.length ? subscribe(signal => fleet.watchEquity({ ids: ids.map(BigInt) }, { signal }), update => {
      if (!update.accountId) return
      for (const [port, selected] of pages) {
        if (selected.includes(Number(update.accountId))) port.postMessage({ type: 'equity', update })
      }
    }) : undefined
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
  pages.set(port, [])
  if (ready) port.postMessage({ type: 'watch', update: ready })
  stopWatch ??= subscribe(signal => fleet.watch({}, { signal }), update => {
    if (!update.accountId && update.reset) ready = update
    if (update.accountId || update.reset) broadcast({ type: 'watch', update })
  }, () => { ready = undefined; broadcast({ type: 'watchLost' }) })
  if (!stopBusiness) stopBusiness = connect('/api/v1/events/stream', listenBusiness, disconnected)
  for (const [topic, snapshot] of snapshots) {
    if (snapshot) port.postMessage(snapshot)
    else requestSnapshot(topic, true)
  }
  const leave = () => {
    if (!pages.delete(port)) return
    port.close()
    syncEquity()
    if (!pages.size) {
      stopWatch?.()
      stopWatch = ready = undefined
      stopBusiness?.()
      stopBusiness = undefined
      disconnected()
      syncNotifications('')
    }
  }
  port.addEventListener('close', leave)
  port.onmessage = ({ data }: MessageEvent<PageRequest>) => {
    if (data.type === 'leave') leave()
    else if (data.type === 'equity') {
      if (!pages.has(port)) return
      pages.set(port, data.ids)
      syncEquity()
    }
    else if (data.type === 'notifications') syncNotifications(data.query)
    else if (data.stream === stream) {
      if (data.type === 'snapshot' && !awaiting.has(data.topic)) restored(data.topic)
      else if (data.type === 'retry') requestSnapshot(data.topic)
    }
  }
}
