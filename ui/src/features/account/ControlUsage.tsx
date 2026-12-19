import { Tooltip } from '@/components/ui/Tooltip'
import { NumberTicker } from '@/components/ui/NumberTicker'
import { formatDuration } from '@/components/ui/duration'
import { apiSend } from '@/lib/api/client'
import { Fragment, useState } from 'react'
import { CircleHelp } from 'lucide-react'
import type { ControlFrame, ControlRule } from '@/stores/liveControl'
import { useControlQuotaWarnings } from '@/features/account/useControlQuotaWarnings'
import { callMetrics, callWarnings, quotaStageName } from '@/features/account/controlWarnings'

type NamedOperation = { key: string; display_name: string }

export function ControlUsage({ frame, operations, groups, commonKeys, search }: {
  search: string
  commonKeys: string[]
  frame?: ControlFrame
  operations: NamedOperation[]
  groups: NamedOperation[]
}) {
  const warnings = useControlQuotaWarnings(frame)
  const live = frame?.status === 'running'
  const matches = (item: NamedOperation) => (item.display_name + ' ' + item.key).toLowerCase().includes(search)
  const visibleGroups = groups.filter(matches)
  const visibleOperations = operations.filter(matches)
  const common = commonKeys.flatMap(key => visibleOperations.find(item => item.key === key) ?? [])
  function row(item: NamedOperation, scope: ControlRule['scope'], symbol?: string) {
    const rules = frame?.rules.filter(rule => rule.operation === item.key && rule.scope === scope && (!symbol || rule.symbol === symbol))
    const minute = rules?.find(rule => rule.rule === 'per_minute')
    const day = rules?.find(rule => rule.rule === 'per_day')
    const interval = rules?.find(rule => rule.rule === 'min_interval_ms')
    const warning = scope === 'account' && warnings.find(w => w.operation === item.key)
    const waiting = frame?.waiting.filter(request =>
      (scope === 'group' || request.operation === item.key) && (!symbol || request.symbol === symbol) &&
      (request.hits.some(hit => scope === 'group' ? hit.scope_key === item.key : hit.scope_type === scope) ||
        (scope === 'account' && request.kind === 'queue'))).length
    const reading = (rule?: ControlRule) => rule?.value == null ? '—' : <>
      {live && !frame?.stale && !frame?.incomplete && scope !== 'symbol' ? <NumberTicker value={rule.value} /> : rule.value}
      {rule.limit != null && <span className="text-ink-3"> / {rule.limit}</span>}
    </>
    return <tr key={symbol == null ? item.key : `symbol:${symbol}`}>
      <th scope="row">{symbol ? <span className="pl-3 text-ink-2">{symbol}</span> : item.display_name}
        {warning && <small><span className="text-warn">{quotaStageName(warning.stage)}{warning.stale && ' · 数据待更新'}</span></small>}
        {!!waiting && <small><span className="text-warn">{waiting} 个请求等待</span></small>}
        {live && interval && interval.estimated_wait_ms > 0 && <small>预计等待 {formatDuration(interval.estimated_wait_ms / 1000, 3)}</small>}
      </th>
      <td className="text-right">{minute?.limit == null ? '—' : reading(minute)}</td>
      <td className="text-right">{reading(day)}</td>
      <td className="text-right">{day?.remaining ?? '—'}</td>
    </tr>
  }
  const table = (label: string, items: NamedOperation[], scope: 'group' | 'account') => <table className="control-table table-fixed">
    <caption>{label}</caption>
    <thead><tr><th className="w-2/5">操作</th><th className="text-right">本分钟 / 额度</th><th className="text-right">今日 / 额度</th><th className="text-right">今日剩余</th></tr></thead>
    <tbody>{items.map(item => <Fragment key={item.key}>{row(item, scope)}
      {scope === 'account' && [...new Set(frame?.rules.filter(rule => rule.operation === item.key && rule.scope === 'symbol' && rule.value != null)
        .map(rule => rule.symbol).filter((symbol): symbol is string => !!symbol))].map(symbol => row(item, 'symbol', symbol))}
    </Fragment>)}</tbody>
  </table>
  const showCalls = frame?.calls && callMetrics.some(([, , label]) => label.includes(search))
  return <>
    {showCalls &&
      <CallCounts key={frame.account_id} frame={frame} />}
    {common.length > 0 && <div aria-label="常用操作今日用量" role="group" className="grid auto-cols-fr grid-flow-col gap-3">
      {common.map(item => {
        const day = frame?.rules.find(rule => rule.scope === 'account' && rule.operation === item.key && rule.rule === 'per_day')
        const warning = warnings.find(w => w.operation === item.key)
        return <article key={item.key} className="rounded-card bg-card p-4">
          <h3 className="text-sm font-medium text-ink-2">{item.display_name}</h3>
          <p className="num my-2 text-2xl font-semibold">{day?.value ?? '—'}
            <span className="ml-1.5 text-xs font-normal text-ink-3">今日已用</span>
          </p>
          <dl className="grid grid-cols-[1fr_auto] gap-x-2 gap-y-1 text-sm">
            <dt className="text-ink-3">每日额度</dt><dd className="num text-right">{day ? day.limit ?? '不限' : '—'}</dd>
            <dt className="text-ink-3">今日剩余</dt><dd className="num text-right">{day?.remaining ?? '—'}</dd>
          </dl>
          {warning && <p className="mt-2 text-xs text-warn">{quotaStageName(warning.stage)}{warning.stale && ' · 数据待更新'}</p>}
        </article>
      })}
    </div>}
    {visibleGroups.length > 0 && table('共享限制', visibleGroups, 'group')}
    {visibleOperations.length > 0 && table('操作用量', visibleOperations, 'account')}
    {search && !showCalls && !visibleGroups.length && !visibleOperations.length && <p className="py-4 text-sm text-ink-3">没有匹配的操作或共享限制</p>}
  </>
}

export function ControlUsageNotice({ frame, editing = false }: { frame: ControlFrame | undefined; editing?: boolean }) {
  const notes = [frame?.status === 'running' ? '放行额度用量' : '今日放行额度累计 · 暂无运行实例']
  if (!frame) notes.splice(0, 1, '用量未知')
  else if (frame.status === 'unknown') notes.splice(0, 1, '运行状态未知 · 保留最后已知用量')
  else if (frame.status === 'incomplete') notes.splice(0, 1, '最后已知用量')
  if (frame?.pending_policy) notes.push('已保存配置下次执行生效')
  if (editing) notes.push('配置含未保存编辑值，用量仍按已生效规则展示')
  if (frame?.stale) notes.push('数据陈旧，保留最后已知值')
  if (frame?.incomplete) notes.push('统计可能不完整')
  if (frame?.sampled_at_ms) notes.push(`${new Date(frame.sampled_at_ms).toLocaleTimeString('zh-CN', { timeZone: frame.timezone ?? undefined })} 更新`)
  return <div className={`flex items-center my-3 gap-2 text-xs leading-5 ${frame?.stale || frame?.incomplete || frame?.pending_policy ? 'text-warn' : 'text-ink-3'}`}>
    <span>{notes.join(' · ')}</span><Tooltip content="统计本地放行并预占额度的尝试，本地校验失败及下游拒绝仍计数。报撤次数在执行器确认发送时累计。运行中按实例实际规则展示；无运行实例时按已保存规则展示历史累计。自然日与分钟窗口沿用账户时区。"><button type="button" aria-label="额度用量统计口径" className="rounded p-1 focus-visible:outline-2 focus-visible:outline-accent"><CircleHelp size={14} /></button></Tooltip>
  </div>
}

function CallCounts({ frame }: { frame: ControlFrame }) {
  const [editing, setEditing] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const reached = callWarnings(frame)
  return <form className="mb-4 rounded-card bg-card p-4" onSubmit={async event => {
    event.preventDefault()
    const data = new FormData(event.currentTarget)
    const limits = Object.fromEntries(callMetrics.map(([, field]) => [field, data.get(field) ? Number(data.get(field)) : null]))
    setBusy(true)
    try {
      await apiSend('PUT', '/account/' + frame.account_id + '/control/call-limits', limits)
      setEditing(false)
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '保存失败')
    } finally {
      setBusy(false)
    }
  }}>
    <div className="flex items-center justify-between gap-3">
      <h3 className="text-sm font-semibold">今日报撤单</h3>
      <div className="flex gap-3 text-xs">
        {editing && <button type="submit" className="text-accent" disabled={busy}>保存</button>}
        <button type="button" disabled={busy} className="text-ink-2" onClick={() => { setEditing(!editing); setError('') }}>{editing ? '取消' : '设置预警'}</button>
      </div>
    </div>
    <div className="my-3 grid grid-cols-3 gap-3">
      {callMetrics.map(([key, field, label]) => {
        const limit = frame.call_limits?.[field]
        return <div key={key} className="min-w-0">
          <div className="text-sm text-ink-2">{label}</div>
          <div className="num text-xl font-semibold">{frame.calls?.[key]}{limit != null && <span className="text-xs font-normal text-ink-3"> / {limit}</span>}</div>
          {reached.includes(label) && <p className="text-xs text-warn">已达阈值</p>}
          {editing && <input aria-label={label + '阈值'} name={field} type="number" min={1} max={1000000000} defaultValue={limit ?? ''} placeholder="留空关闭" className="mt-2 h-9 w-full rounded-lg border border-line bg-field px-2 text-sm" />}
        </div>
      })}
    </div>
    <p className="text-xs text-ink-3">按账户时区统计执行器确认发送的请求，含柜台拒绝。预警不限制交易。</p>
    {error && <p role="alert" className="text-xs text-warn">{error}</p>}
  </form>
}
