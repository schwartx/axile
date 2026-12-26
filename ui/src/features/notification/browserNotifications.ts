import { create } from 'zustand'
import type { SystemNotificationResult } from '@/lib/api/init'
import { orderDirection } from '@/features/account/currentOrdersModel'
import { portfolioQuantityUnit } from '@/features/portfolio/portfolioMarkets'
import { useBrokerCatalogStore } from '@/stores/brokers'
import { useDomainStore } from '@/stores/domain'

const prefix = 'axile.browserNotifications.'
export const accountKinds = ['order', 'trade', 'execution'] as const
export type Kind = typeof accountKinds[number]
export const kindLabel = { order: '委托回报', trade: '成交回报', execution: '执行结果' } as const
export type Scope = number | 'system' | `${number}.order` | `${number}.trade`
export const preferenceKey = (scope: Scope) => prefix + scope
// 旧账户键继续表示执行结果，升级不会自动打开逐笔提醒。
export const accountScope = (id: number, kind: Kind): Scope => kind === 'execution' ? id : `${id}.${kind}`
/** 无法读取偏好时不发送通知，设置页用 null 提示用户检查站点存储。 */
export function enabled(scope: Scope): boolean | null {
  if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return false
  try { return localStorage.getItem(preferenceKey(scope)) === 'on' }
  catch { return null }
}

export function subscriptions(keys: string[], read: (key: string) => string | null) {
  const params = new URLSearchParams()
  for (const key of keys.sort()) {
    if (!key.startsWith(prefix) || read(key) !== 'on') continue
    const match = /^(\d+)(?:\.(order|trade))?$/.exec(key.slice(prefix.length))
    if (match && Number.isSafeInteger(Number(match[1])) && Number(match[1]) > 0) params.append(match[2] ?? 'execution', match[1])
  }
  return params.toString()
}

// 跨标签去重仍由 Web Lock 和站点存储负责。存储失败时只在当前页面保留最近的记录。
const pendingTags = new Map<string, string[]>()

function readTags(key: string): string[] | null {
  let raw: string | null
  try { raw = localStorage.getItem(key) }
  catch { return null }
  try {
    const tags: unknown = JSON.parse(raw ?? '[]')
    return Array.isArray(tags) ? tags.slice(-100).filter(tag => typeof tag === 'string') : []
  } catch { return [] }
}

async function show(scope: Scope, tag: string, title: string, body: string, path: string) {
  if (!enabled(scope)) return
  const key = 'axile.shownNotifications.' + scope
  await navigator.locks.request(key, () => {
    if (!enabled(scope)) return
    const stored = readTags(key)
    const pending = pendingTags.get(key) ?? []
    if (stored?.includes(tag) || pending.includes(tag)) return
    const notification = new Notification(title, { body, tag })
    notification.onclick = () => { window.focus(); window.location.assign(path); notification.close() }
    const recent = [...pending, tag].slice(-100)
    // 读取失败时不覆盖其他标签页已经保存的记录。
    if (stored) {
      try {
        localStorage.setItem(key, JSON.stringify([...stored, ...recent].slice(-100)))
        pendingTags.delete(key)
        return
      } catch { /* 存储恢复后随下一条通知一起写回。 */ }
    }
    pendingTags.set(key, recent)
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

export const useNotificationResult = create<{ data?: SystemNotificationResult; error: Error | null }>(() => ({ error: null }))

export function receiveNotificationResult(result: SystemNotificationResult) {
  const last = useNotificationResult.getState().data?.finished_at
  useNotificationResult.setState({ data: result, error: null })
  if (last !== undefined && last !== result.finished_at && result.finished_at) {
    alertNotification({ id: result.finished_at, time: result.finished_at, kind: result.event_type ?? '', account_id: result.account_id ?? undefined,
      account: result.account_id == null ? undefined : '账户 #' + result.account_id, execution_id: result.execution_id ?? undefined })
  }
}

type Fill = {
  symbol: string; direction?: string; volume?: number; price?: number; value?: number
  price_currency?: string | null; value_currency?: string | null
}
export interface FeedEvent extends Fill {
  id: number; kind: Kind; key: string; account: string; execution?: string; status: string
  filled?: number; trades?: Fill[]; equity?: number; currency?: string; change?: number
}
const labels: Record<string, string> = { SUCCEEDED: '执行成功', FAILED: '执行失败', TERMINATED: '已终止', NOOP: '无需调仓', SKIPPED: '已跳过', BLOCKED: '执行受阻', PARTIAL: '部分成功' }

export async function displayAccountNotification(event: FeedEvent) {
  const account = useDomainStore.getState().accounts?.find(row => row.account_id === event.id)
  const unit = portfolioQuantityUnit(useBrokerCatalogStore.getState().brokers ?? [], account?.market, account?.broker_type)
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
  await show(accountScope(event.id, event.kind), event.key, `${event.account} · ${title}`, body, path)
}

export function startAccountNotifications(select: (query: string) => void) {
  function sync() {
    let query = ''
    if (typeof Notification !== 'undefined' && Notification.permission === 'granted') {
      try { query = subscriptions(Object.keys(localStorage), key => localStorage.getItem(key)) }
      catch { /* 读不到订阅偏好时也要撤下原有订阅。 */ }
    }
    select(query)
  }
  const changes = ['browser-notifications-change', 'storage', 'focus']
  for (const name of changes) window.addEventListener(name, sync)
  sync()
  return () => {
    for (const name of changes) window.removeEventListener(name, sync)
  }
}
