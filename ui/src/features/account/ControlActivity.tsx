import { useMemo } from 'react'
import { Clock3 } from 'lucide-react'
import { formatDuration } from '@/components/ui/duration'
import type { ControlFrame } from '@/stores/liveControl'

const OUTCOME: Record<string, string> = {
  submitted: '已提交，最终结果未知', accepted: '已提交，最终结果未知', pending: '结果未知',
  downstream_error: '下游异常', broker_rejected: '柜台拒绝', broker_sync_rejected: '柜台同步拒绝',
  broker_acknowledged: '柜台已确认', policy_blocked: '规则阻断', fetched: '查询已返回',
}
const priority = (value: number) => ({ 0: '最优先', 10: '高', 20: '中', 100: '普通' }[value] ?? `优先级 ${value}`)
function hitMessage(hit: unknown): string {
  if (hit == null || typeof hit !== 'object' || !('message' in hit)) return ''
  return typeof hit.message === 'string' ? hit.message : ''
}
function recordReason(metadata: Record<string, unknown>): string {
  const direct = hitMessage(metadata.account_control_hit)
  const waits = metadata.account_control_wait_hits
  const waitMessages = Array.isArray(waits) ? waits.map(hitMessage) : []
  const error = typeof metadata.error_msg === 'string' ? metadata.error_msg
    : typeof metadata.error_id === 'number' ? `柜台错误码 ${metadata.error_id}` : ''
  return [...new Set([direct, ...waitMessages, error].filter(Boolean))].join('；')
}

export function ControlWaitingSection({ frame, operationNames, search }: { search: string; frame: ControlFrame | undefined; operationNames: Record<string, string> }) {
  const unknown = !frame || frame.status === 'unknown' || frame.status === 'incomplete'
  const waiting = frame?.waiting.filter(request =>
    [request.operation, operationNames[request.operation], request.symbol ?? '账户'].join(' ').toLowerCase().includes(search)) ?? []
  return <div role="region" aria-label="等待请求">
    {frame?.stale && <p className="mb-2 text-[12px] text-warn">数据陈旧，以下为最后已知等待状态。</p>}
    {waiting.length > 0 && <table className="control-table table-fixed">
      <caption>等待中 <span className="num text-ink-3">{search ? waiting.length : frame?.waiting_total}</span></caption>
      <thead><tr><th className="w-1/5">操作 / 范围</th><th>原因</th><th className="w-20">排队优先</th><th className="w-24">已等待</th><th className="w-24">预计再等</th></tr></thead>
      <tbody>{waiting.map(request => <tr key={request.id}>
        <th scope="row">{operationNames[request.operation] ?? '其他操作'}<small>{request.symbol ?? '账户'}</small></th>
        <td><span className="text-warn">{request.kind === 'quota' ? '额度等待' : '排队等待'}</span>
          {request.hits.length > 0 && <small>{request.hits.map(hitMessage).filter(Boolean).join('；')}</small>}</td>
        <td>{priority(request.priority)}</td><td className="num">{formatDuration(request.waited_ms / 1000, 1)}</td>
        <td className="num">{request.estimated_wait_ms == null ? '—' : formatDuration(request.estimated_wait_ms / 1000, 1)}</td>
      </tr>)}</tbody>
    </table>}
    {!waiting.length && <div className="flex min-h-40 flex-col items-center justify-center gap-3 text-sm text-ink-3">
      <Clock3 size={24} aria-hidden />{frame?.waiting.length ? '没有匹配的等待请求' : unknown ? '等待状态未知' : frame.stale ? '最后一次快照中暂无等待请求' : '暂无等待请求'}
    </div>}
    {!!frame && frame.waiting_total > frame.waiting.length && <p className="mt-2 text-[12px] text-ink-3">共 {frame.waiting_total} 个等待请求，显示前 {frame.waiting.length} 项</p>}
    {waiting.length > 0 && <p className="mt-2 text-[12px] text-ink-3">预计时间仅供参考，新请求和配置变化可能改变放行时间。</p>}
  </div>
}

export function ControlRecentRecords({ frame, operationNames }: { frame: ControlFrame | undefined; operationNames: Record<string, string> }) {
  const timestamp = useMemo(() => new Intl.DateTimeFormat('zh-CN', {
    timeZone: frame?.timezone ?? undefined, dateStyle: 'short', timeStyle: 'medium', hour12: false,
  }), [frame?.timezone])
  return <section aria-label="最近记录" className="min-w-0">
    {frame?.stale && <p className="mb-2 text-[12px] text-warn">数据陈旧，保留最后已知记录。</p>}
    {frame?.incomplete && <p className="mb-2 text-[12px] text-warn">统计可能不完整，记录不保证覆盖异常退出前的全部请求。</p>}
    {!!frame?.records.length && <table className="control-table table-fixed">
      <thead><tr><th className="w-40">时间</th><th className="w-1/5">操作 / 范围</th><th className="w-24">本地决策</th><th>执行结果</th></tr></thead>
      <tbody>{frame.records.map(record => {
        const reason = recordReason(record.metadata)
        const blocked = record.decision === 'blocked'
        const failed = ['downstream_error', 'broker_rejected', 'broker_sync_rejected'].includes(record.outcome)
        const outcome = OUTCOME[record.outcome] ?? '结果未知'
        return <tr key={record.event_uid}>
          <td className="num text-ink-3">{timestamp.format(record.occurred_at_ms)}</td>
          <th scope="row">{operationNames[record.operation] ?? '其他操作'}<small>{record.symbol ?? '账户'}</small></th>
          <td className={blocked ? 'text-warn' : ''}>{blocked ? '本地阻断' : '已放行'}</td>
          <td className={failed ? 'text-warn' : ''}>
            {reason ? <details open={blocked || failed}>
              <summary className="w-fit cursor-pointer rounded focus-visible:outline-2 focus-visible:outline-accent">{outcome}</summary>
              <small className="break-words">{reason}</small>
            </details> : outcome}
          </td>
        </tr>
      })}</tbody>
    </table>}
    {!frame?.records.length && <p className="text-[13px] text-ink-3">{!frame || frame.status === 'unknown' ? '记录未知' : '暂无记录'}</p>}
    <p className="mt-2 text-[12px] text-ink-3">最近最多 100 条；本地放行仍计入额度，后续拒绝或异常不回退计数。</p>
  </section>
}
