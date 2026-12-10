import type { ControlFrame } from '@/stores/liveControl'
import { OrderSubmissionUsage } from '@/features/account/ControlUsage'
import { useEffect, useState } from 'react'
import { apiGet, apiSend } from '@/lib/api/client'
import { InkRewrite } from '@/components/ui/InkRewrite'

export interface SubmissionMonitorData {
  settings: { order_limit: number | null; combined_limit: number | null; timezone: string; revision: number; updated_at_ms: number | null }
  control_date: string
  scope: string
  sampled_at_ms?: number
  metrics: { metric: 'order_calls' | 'combined_calls'; value: number; unknown: number; limit: number | null; state: 'disabled' | 'below' | 'unknown' | 'reached' }[]
  warnings: { event_uid: string; metric: string; value: number; limit: number; occurred_at_ms: number; control_date: string; timezone: string }[]
}

function parseSubmissionLimit(value: string): number | null {
  if (value.trim() === '') return null
  if (!/^[1-9][0-9]*$/.test(value) || Number(value) > 1_000_000_000) throw new Error('阈值须为 1～1000000000 的整数，留空关闭')
  return Number(value)
}

const names = { order_calls: '报单调用', combined_calls: '报撤合计' }

/** 原生调用阈值独立保存，展示持久化的当笔触发事实。 */
export function SubmissionMonitor({ accountId, frame, search }: { search: string; accountId: number; frame: ControlFrame }) {
  const [data, setData] = useState<SubmissionMonitorData | null>(null)
  const [order, setOrder] = useState('')
  const [combined, setCombined] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [attempt, setAttempt] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    apiGet<SubmissionMonitorData>(`/account/${accountId}/orders/monitor`, controller.signal).then(value => {
      if (controller.signal.aborted) return
      setData(value); setOrder(String(value.settings.order_limit ?? '')); setCombined(String(value.settings.combined_limit ?? '')); setError(null)
    }).catch(reason => { if (!controller.signal.aborted) setError(String(reason instanceof Error ? reason.message : reason)) })
    return () => controller.abort()
  }, [accountId, attempt])
  const live = frame.submission_monitor
  const current = live && data && live.settings.revision >= data.settings.revision && (live.sampled_at_ms ?? 0) >= (data.sampled_at_ms ?? 0) ? live : data
  const dirty = data != null && (order !== String(data.settings.order_limit ?? '') || combined !== String(data.settings.combined_limit ?? ''))
  const save = async () => {
    try {
      const payload = { order_limit: parseSubmissionLimit(order), combined_limit: parseSubmissionLimit(combined) }
      setBusy(true); setError(null)
      const value = await apiSend<SubmissionMonitorData>('PUT', `/account/${accountId}/orders/monitor`, payload)
      setData(value); setOrder(String(value.settings.order_limit ?? '')); setCombined(String(value.settings.combined_limit ?? ''))
    } catch (reason) { setError(String(reason instanceof Error ? reason.message : reason)) }
    finally { setBusy(false) }
  }
  const matches = (metric: keyof typeof names) => (names[metric] + '阈值 ' + metric).includes(search)
  const hasMatch = matches('order_calls') || matches('combined_calls')
  return <section className="mt-4">
    <div className="grid grid-cols-2 gap-3">
      {current?.metrics.filter(metric => matches(metric.metric)).map(metric => <div key={metric.metric} className="rounded-card bg-card px-4 py-3">
        <h3 className="text-sm font-medium text-ink-2">{names[metric.metric]}</h3>
        <p className="num mt-1 text-2xl font-semibold">{metric.value}<span className="ml-1 text-sm font-normal text-ink-3">{metric.limit == null ? '次' : `/ ${metric.limit} 次`}</span></p>
        <div className={`mt-1 text-xs ${metric.state === 'reached' || metric.state === 'unknown' ? 'text-warn' : 'text-ink-3'}`}>
          <InkRewrite text={metric.state === 'reached' ? '已达阈值' : metric.state === 'unknown' ? '存在待确认调用，是否达值未知' : metric.state === 'below' ? '已确认调用未达阈值' : '预警关闭 · 仅统计'} />
          {metric.unknown > 0 && ` · 待确认 ${metric.unknown}`}
        </div>
      </div>)}
    </div>
    {!search && <OrderSubmissionUsage frame={frame} />}
    {!hasMatch && <p className="py-4 text-sm text-ink-3">没有匹配的监测指标</p>}
    <div className="mt-5 space-y-3">
    <div hidden={!hasMatch}>
    <h3 className="text-sm font-semibold">预警阈值</h3>
    <p className="text-[13px] leading-5 text-ink-3">按{current?.settings.timezone ?? '账户时区'}自然日统计。报撤合计包含同步拒绝，待确认调用单列。达到阈值时提醒，交易额度保持原值。</p>
    {current?.warnings.filter(event => matches(event.metric === 'order_calls' ? 'order_calls' : 'combined_calls')).map(event => <p key={event.event_uid} className="num text-xs text-warn">{event.metric === 'order_calls' ? '报单调用' : '报撤合计'}预警：触发时 {event.value}/{event.limit} · {new Date(event.occurred_at_ms).toLocaleTimeString('zh-CN', { timeZone: event.timezone })}</p>)}
    <div className="divide-y divide-line">
      <label hidden={!matches('order_calls')} className="flex items-center justify-between gap-4 py-2.5 text-sm text-ink-2">报单调用阈值<input aria-label="报单调用阈值" inputMode="numeric" placeholder="留空关闭" value={order} disabled={!data || busy} onChange={event => setOrder(event.target.value)} className="h-9 w-36 rounded-lg border border-line bg-field px-2 text-sm outline-none focus:border-accent" /></label>
      <label hidden={!matches('combined_calls')} className="flex items-center justify-between gap-4 py-2.5 text-sm text-ink-2">报撤合计阈值<input aria-label="报撤合计阈值" inputMode="numeric" placeholder="留空关闭" value={combined} disabled={!data || busy} onChange={event => setCombined(event.target.value)} className="h-9 w-36 rounded-lg border border-line bg-field px-2 text-sm outline-none focus:border-accent" /></label>
    </div>
    </div>
    {dirty && <button type="button" disabled={busy} onClick={() => void save()} className="ml-auto block rounded-lg bg-accent-solid px-3 py-2 text-sm font-medium text-on-accent disabled:opacity-45">{busy ? '正在保存…' : '保存监测阈值'}</button>}
    {error && <p role="alert" className="text-xs text-warn">{error} <button type="button" onClick={() => setAttempt(value => value + 1)} className="text-accent">重新读取</button></p>}
    </div>
  </section>
}
