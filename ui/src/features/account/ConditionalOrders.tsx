import { useEffect, useState } from 'react'
import { ChevronRight, Radar, TriangleAlert } from 'lucide-react'
import { CenteredModal } from '@/components/ui/CenteredModal'
import { subscribeAccount, type AccountUpdate } from '@/lib/api/runtime'
import { WatchRequest_Topic as Topic, type ConditionalSummary, type ConditionalGroup, type ConditionalOrder } from '@/lib/api/runtime/account_pb'
import { formatBeijingTimestamp } from '@/lib/scheduleTime'

const names: Record<string, string> = {
  take_profit: '止盈', stop_loss: '止损', above: '价格上限', below: '价格下限',
  cancel_entry: '撤余单', exit_at: '定时退出',
}
const states: Record<string, string> = {
  pending: '等待主单成交', active: '保护中', exiting: '退出中', closed: '已结束',
  waiting: '待激活', monitoring: '监控中', triggered: '已触发', executing: '执行中',
  partial: '部分完成', blocked: '已阻断', completed: '已完成', cancelled: '已撤销',
  expired: '已过期', invalidated: '已失效',
}
const basis: Record<string, string> = { last: '最新价', bid: '买一价', ask: '卖一价' }
const numbers = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 10, useGrouping: false })
const show = (value?: number) => value == null ? '—' : numbers.format(value)
function time(ms?: bigint) {
  const date = new Date(Number(ms))
  return ms && Number.isFinite(date.getTime()) ? formatBeijingTimestamp(date.toISOString()).slice(5, 19) : '—'
}

function status(s: ConditionalSummary, stale: boolean) {
  if (stale) return '状态待同步'
  if (s.state === 'offline') return '监控已中断'
  if (s.blocked) return `${s.blocked} 个阻断`
  if (s.state === 'recovering') return '恢复核对中'
  if (s.triggered) return `${s.triggered} 个已触发待处理`
  if (s.state !== 'running') return '监控异常'
  if (s.executing) return `${s.executing} 个已报在途`
  return s.monitoring ? '监控中' : '等待激活'
}

function threshold(order: ConditionalOrder, long: boolean) {
  if (order.dueMs) return time(order.dueMs)
  if (order.level == null) return '成交后确定'
  const above = order.kind === 'above' || (order.kind === 'take_profit' && long) || (order.kind === 'stop_loss' && !long)
  return `${above ? '≥' : '≤'} ${show(order.level)}`
}

function Group({ group: g, initial, paused }: { group: ConditionalGroup; initial: boolean; paused: boolean }) {
  const [expanded, setExpanded] = useState(initial)
  const [selected, setSelected] = useState<string>()
  const order = g.orders.find(item => item.id === selected)
  return <section className="border-t border-line py-2 first:border-t-0">
    <button type="button" className="flex w-full flex-wrap items-center gap-x-3 gap-y-1 rounded-chip py-2 text-left focus-visible:outline-2 focus-visible:outline-accent hover:bg-fill"
      aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
      <ChevronRight size={15} aria-hidden className={`text-ink-2 motion-safe:transition-transform ${expanded ? 'rotate-90' : ''}`} />
      <strong className="break-all text-sm text-ink-1">{g.symbol}</strong>
      <span className={g.long ? 'text-up' : 'text-down'}>{g.long ? '多头' : '空头'}</span>
      <span>剩余保护 <b className="text-ink-1">{show(g.remaining)}</b></span>
      <span className={`ml-auto ${g.reason ? 'text-warn' : 'text-ink-2'}`}>{g.clearId ? '整户清仓接管' : paused && g.state === 'active' ? '保护待确认' : states[g.state]}</span>
    </button>
    {g.reason && <p className="mb-2 break-words text-warn">{g.reason}</p>}
    {expanded && <div className="pb-1 sm:pl-7">
      <p className="flex flex-wrap gap-x-2 break-all"><span>{g.source}</span><span>{g.relation}</span><span>{g.id}</span></p>
      <dl className="my-3 grid grid-cols-2 gap-y-2 sm:grid-cols-4">
        {([['成交均价', g.average], [basis[g.basis], paused ? undefined : g.latest], ['已平', g.closed], ['退出在途', g.pending], ['同向持仓', g.held], ['同向可平', g.available], ['各组占用', g.assigned]] as const).map(([label, value]) =>
          <div key={label}><dt>{label}</dt><dd className="mt-0.5 text-sm font-medium text-ink-1">{show(value)}</dd></div>)}
      </dl>
      <div className="grid grid-cols-[1fr_1.65fr_1fr_1fr] gap-x-2 border-b border-line py-1.5">
        <span>条件</span><span>触发条件</span><span className="text-right">数量</span><span className="text-right">状态</span>
      </div>
      {g.orders.map(item => <button type="button" key={item.id} aria-expanded={item.id === selected}
        onClick={() => setSelected(item.id === selected ? undefined : item.id)}
        className={`grid w-full grid-cols-[1fr_1.65fr_1fr_1fr] items-center gap-x-2 break-words rounded-chip py-2 text-left hover:bg-fill focus-visible:outline-2 focus-visible:outline-accent ${item.id === selected ? 'bg-fill' : ''}`}>
        <span className="flex items-center text-ink-1"><ChevronRight aria-hidden size={12} className={item.id === selected ? 'rotate-90' : ''} />{names[item.kind]}</span>
        <span>{threshold(item, g.long)}</span>
        <span className="text-right">{item.kind === 'cancel_entry' ? '余量' : item.quantity == null ? '全部' : show(item.quantity)}</span>
        <span className={`text-right ${item.state === 'blocked' ? 'text-warn' : 'text-ink-1'}`}>{item.state === 'monitoring' && (paused || g.reason) ? '待核对' : states[item.state]}</span>
      </button>)}
      {order && <div className="space-y-1.5 border-t border-line py-3 leading-relaxed [overflow-wrap:anywhere]">
        <p className="text-ink-1">{names[order.kind]} · {order.id}</p>
        <p>主单 {g.parent || '—'}　来源实例 {g.execution}</p>
        {g.clearId && <p>清仓执行 {g.clearId}</p>}
        {g.expiresMs && <p>有效期至 {time(g.expiresMs)}</p>}
        {order.triggeredMs && <p>触发于 {time(order.triggeredMs)}　触发时行情 {show(order.evidence)}</p>}
        {order.quoteMs && <p>触发行情时间 {time(order.quoteMs)}</p>}
        {g.fills.map(fill => <p key={fill.orderId + '/' + fill.tradeId}>
          {fill.opening ? '开仓' : '平仓'}成交 {show(fill.quantity)} × {show(fill.price)}　委托 {fill.orderId} · 成交 {fill.tradeId}
        </p>)}
        <h4 className="pt-1 font-medium text-ink-1">保护组记录</h4>
        {g.events.map((event, i) => <p key={i} className="flex flex-wrap gap-x-3">
          <span className="shrink-0">{time(event.at)}</span><span>{event.message}</span>
        </p>)}
      </div>}
    </div>}
  </section>
}

/** 打开时改订包含摘要的完整帧，气泡与弹窗始终使用同一版本。 */
export function ConditionalOrders({ accountId }: { accountId: number }) {
  const [open, setOpen] = useState(false)
  const [view, setView] = useState<{ frame: AccountUpdate; detail: boolean; stale: boolean }>()
  useEffect(() => subscribeAccount(accountId, { topic: open ? Topic.CONDITIONAL_DETAIL : Topic.CONDITIONAL_SUMMARY }, frame => {
    setView(old => frame?.conditionalSummary && Number(frame.accountId) === accountId
      ? { frame, detail: open, stale: false }
      : old && { ...old, stale: true })
  }), [accountId, open])
  const summary = view?.frame.conditionalSummary
  if (!view || !summary || (!summary.active && !open)) return null
  const warning = view.stale || summary.triggered > 0 || summary.blocked > 0 || summary.state !== 'running'
  const Icon = warning ? TriangleAlert : Radar
  const label = status(summary, view.stale)
  return <>
    <button type="button" aria-haspopup="dialog" aria-expanded={open} onClick={() => setOpen(true)}
      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs font-medium tabular-nums focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent ${warning ? 'border-warn/40 bg-warn-tint text-warn hover:bg-warn/15' : 'border-accent/30 bg-accent/10 text-accent hover:bg-accent/15'}`}>
      <Icon aria-hidden size={14} />条件单 {summary.active} 个 · {label}
    </button>
    <CenteredModal open={open} onClose={() => setOpen(false)} title="条件单" widthClassName="w-[640px]"
      subtitle={`${summary.active} 个未结束 · ${summary.groups} 个保护组 · ${label}`}
      footer={<div className="border-t border-line px-5 py-3 text-xs text-ink-2">本地监控 · 账户进程离线期间无法触发价格条件。触发价不代表成交价。</div>}>
      <div className="text-xs tabular-nums text-ink-2">
        {warning && <p role="status" className="mb-2 break-words text-warn">{summary.reason || label} · 最近更新 {time(summary.updatedMs)}</p>}
        {!summary.active ? <p className="py-5 text-center">暂无未结束的条件单</p> : !view.detail
          ? <p className="py-5 text-center">{view.stale ? '连接恢复后更新明细' : '正在读取明细…'}</p>
          : view.frame.conditionalGroups.map((g, i) => <Group group={g} key={g.id} initial={i === 0} paused={view.stale || ['offline', 'recovering'].includes(summary.state) || (summary.state === 'degraded' && !view.frame.conditionalGroups.some(row => row.reason))} />)}
      </div>
    </CenteredModal>
  </>
}
