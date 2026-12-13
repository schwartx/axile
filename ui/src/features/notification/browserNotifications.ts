import { getSystemNotificationResult } from '@/lib/api/init'
import { orderDirection } from '@/features/account/currentOrdersModel'
import { portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import { useChannelCatalogStore } from '@/stores/channels'
import { useDomainStore } from '@/stores/domain'

const prefix = 'axile.browserNotifications.'
export const accountKinds = ['order', 'trade', 'execution'] as const
export type Kind = typeof accountKinds[number]
export const kindLabel = { order: '委托回报', trade: '成交回报', execution: '执行结果' } as const
export type Scope = number | 'system' | `${number}.order` | `${number}.trade`
export const preferenceKey = (scope: Scope) => prefix + scope
// 旧账户键继续表示执行结果，升级不会自动打开逐笔提醒。
export const accountScope = (id: number, kind: Kind): Scope => kind === 'execution' ? id : `${id}.${kind}`
export const enabled = (scope: Scope) => typeof Notification !== 'undefined' && Notification.permission === 'granted' && localStorage.getItem(preferenceKey(scope)) === 'on'

export function subscriptions(keys: string[], read: (key: string) => string | null) {
  const params = new URLSearchParams()
  for (const key of keys.sort()) {
    if (!key.startsWith(prefix) || read(key) !== 'on') continue
    const match = /^(\d+)(?:\.(order|trade))?$/.exec(key.slice(prefix.length))
    if (match && Number.isSafeInteger(Number(match[1])) && Number(match[1]) > 0) params.append(match[2] ?? 'execution', match[1])
  }
  return params.toString()
}

async function show(scope: Scope, tag: string, title: string, body: string, path: string, active = () => true) {
  if (!active() || !enabled(scope)) return
  const key = 'axile.shownNotifications.' + scope
  await navigator.locks.request(key, () => {
    if (!active() || !enabled(scope)) return
    const recent: string[] = JSON.parse(localStorage.getItem(key) ?? '[]')
    if (recent.includes(tag)) return
    const notification = new Notification(title, { body, tag })
    localStorage.setItem(key, JSON.stringify([...recent.slice(-99), tag]))
    notification.onclick = () => { window.focus(); window.location.assign(path); notification.close() }
  })
}

const number = (value?: number | null) => value == null ? '—' : value.toLocaleString('zh-CN', { maximumFractionDigits: 8 })
export function tradeLine(trade: Fill, unit: string) {
  const price = number(trade.price) + (trade.price_currency ? ` ${trade.price_currency}` : '')
  const value = number(trade.value) + (trade.value_currency ? ` ${trade.value_currency}` : '')
  return `${orderDirection(trade.direction?.split('.').at(-1)?.toUpperCase() ?? '')}　${trade.symbol ?? '—'}　${number(trade.volume)}${unit}（${price}，货值 ${value}）`
}
export interface SystemAlert { id: string; kind: string; summary?: string; time: string; account?: string; account_id?: number; execution_id?: string }
export function alertNotification(alert: SystemAlert) {
  const title = alert.kind === 'account_control.warning' ? '额度预警' : alert.kind === 'execution_timeout' ? '执行超时' : alert.kind === 'account_connection_failure' ? '账户连接故障' : '执行异常'
  const path = alert.account_id && alert.execution_id ? `/accounts/${alert.account_id}/executions/${encodeURIComponent(alert.execution_id)}` : '/?settings=alert'
  void show('system', alert.id, '🔴 ' + title, [alert.account ?? '系统告警', new Date(alert.time).toLocaleString('zh-CN')].join(' · ') + (alert.summary ? '\n' + alert.summary : ''), path).catch(console.error)
}

export function startAlertNotifications() {
  let last: string | null | undefined
  let pending = false
  let stopped = false
  async function poll() {
    if (!enabled('system')) { last = undefined; return }
    if (pending) return
    pending = true
    try {
      const r = await getSystemNotificationResult()
      if (stopped || !enabled('system')) return
      if (last !== undefined && last !== r.finished_at && r.finished_at) {
        alertNotification({ id: r.finished_at, time: r.finished_at, kind: r.event_type ?? '', account_id: r.account_id ?? undefined,
          account: r.account_id == null ? undefined : '账户 #' + r.account_id, execution_id: r.execution_id ?? undefined })
      }
      last = r.finished_at
    } catch (error) { console.error(error) }
    finally { pending = false }
  }
  void poll()
  const timer = window.setInterval(poll, 10000)
  window.addEventListener('browser-notifications-change', poll)
  return () => { stopped = true; window.clearInterval(timer); window.removeEventListener('browser-notifications-change', poll) }
}

type Fill = {
  symbol: string; direction?: string; volume?: number; price?: number; value?: number
  price_currency?: string | null; value_currency?: string | null
}
interface FeedEvent extends Fill {
  id: number; kind: Kind; key: string; account: string; execution?: string; status: string
  filled?: number; trades?: Fill[]; equity?: number; currency?: string; change?: number
}
const labels: Record<string, string> = { SUCCEEDED: '执行成功', FAILED: '执行失败', TERMINATED: '已终止', NOOP: '无需调仓', SKIPPED: '已跳过', BLOCKED: '执行受阻', PARTIAL: '部分成功' }

async function display(event: FeedEvent, active: () => boolean) {
  const account = useDomainStore.getState().accounts?.find(row => row.account_id === event.id)
  const unit = portfolioQuantityUnit(useChannelCatalogStore.getState().channels ?? [], account?.market, account?.trade_channel)
  const fill = (t: Fill) => tradeLine(t, unit)
  let title: string
  let body: string
  switch (event.kind) {
    case 'execution': {
      title = labels[event.status] ?? '执行结束'
      const change = event.change == null ? '—' : `${event.change > 0 ? '🔴 +' : event.change < 0 ? '🟢 ' : ''}${(event.change * 100).toFixed(2)}%`
      body = [`总权益 ${number(event.equity)} ${event.currency ?? ''}　今日 ${change}`, ...(event.trades ?? []).map(fill)].join('\n')
      break
    }
    case 'trade': title = '成交回报'; body = fill(event); break
    case 'order':
      title = '委托' + event.status
      body = `${orderDirection(event.direction?.split('.').at(-1) ?? '')}　${event.symbol ?? '—'}　${number(event.volume)}${unit}（委托价 ${number(event.price)}）\n累计成交 ${number(event.filled)}${unit}`
      break
  }
  const path = `/accounts/${event.id}` + (event.execution ? '/executions/' + encodeURIComponent(event.execution) : '')
  await show(accountScope(event.id, event.kind), event.key, `${event.account} · ${title}`, body, path, active)
}

export function startAccountNotifications() {
  const streams = new Map<EventSource, Set<Scope>>()
  let query = ''
  function close(stream: EventSource) {
    streams.delete(stream)
    stream.close()
  }
  function sync() {
    const next = typeof Notification !== 'undefined' && Notification.permission === 'granted'
      ? subscriptions(Object.keys(localStorage), key => localStorage.getItem(key)) : ''
    if (query === next) return
    query = next
    const wanted = new Set<Scope>()
    new URLSearchParams(next).forEach((id, kind) => wanted.add(accountScope(Number(id), kind as Kind)))
    // 保留连续开启的栏目，直到新连接已取得水位；关闭再开启的栏目必须用新水位。
    for (const [stream, scopes] of streams) {
      for (const scope of scopes) if (!wanted.has(scope)) scopes.delete(scope)
      if (!scopes.size) close(stream)
    }
    if (!next) return
    const stream = new EventSource('/api/v1/events/browser-notifications?' + next)
    streams.set(stream, wanted)
    stream.addEventListener('ready', () => {
      if (query !== next || !streams.has(stream)) return
      for (const old of streams.keys()) if (old !== stream) close(old)
    })
    stream.onmessage = e => {
      const event: FeedEvent = JSON.parse(e.data)
      const active = () => streams.get(stream)?.has(accountScope(event.id, event.kind)) === true
      if (active()) void display(event, active).catch(console.error)
    }
  }
  function stop() { for (const stream of streams.keys()) close(stream); query = '' }
  const changes = ['browser-notifications-change', 'storage', 'focus', 'pageshow']
  for (const name of changes) window.addEventListener(name, sync)
  window.addEventListener('pagehide', stop)
  sync()
  return () => {
    stop()
    for (const name of changes) window.removeEventListener(name, sync)
    window.removeEventListener('pagehide', stop)
  }
}
